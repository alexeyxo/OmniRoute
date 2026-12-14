import { createHmac, createHash, generateKeyPairSync, sign } from "node:crypto";
import { WebSocket, WebSocketServer } from "ws";
import { encode, decode } from "@msgpack/msgpack";
import { createServer } from "node:http";
import { once } from "node:events";
import assert from "node:assert/strict";
export default async function remaining({ pair, call, start, ref }) {
  process.env.API_KEY_SECRET = crypto.randomUUID();
  process.env.OMNIROUTE_ENABLE_LIVE_WS = "false";
  const { db } = await start({ OMNIROUTE_ENABLE_LIVE_WS: "false" });
  const rule = "providers/[id]/interception-rules",
    id = { id: "openai" };
  await pair(rule, "GET", 200, undefined, id);
  await pair(
    rule,
    "PUT",
    200,
    {
      interceptSearch: false,
      fetchBackend: "jina",
      unknown: true,
      models: {
        " demo ": { interceptFetch: true, fetchProxyUrl: " https://example.com/ " },
        empty: {},
      },
    },
    id
  );
  assert.deepEqual(await pair(rule, "GET", 200, undefined, id), {
    interceptSearch: false,
    fetchBackend: "jina",
    models: { demo: { interceptFetch: true, fetchProxyUrl: "https://example.com/" } },
  });
  await pair(rule, "PUT", 400, { interceptFetch: "yes" }, id);
  await pair(rule, "PUT", 400, "{", id);
  await pair(rule, "DELETE", 200, undefined, id);
  assert.deepEqual(await pair(rule, "GET", 200, undefined, id), {});
  await pair("vnc-session", "GET", 200);
  await pair("v1/ws", "GET", 426);
  await pair("v1/ws", "GET", 200, undefined, {}, {}, "?handshake=1");
  assert.equal((await call("v1/ws")).headers.get("upgrade"), "websocket");
  await pair("v1/session-leases", "POST", 401, {});
  const { createApiKey } = await import("../../src/lib/db/apiKeys.ts");
  const { createProviderConnection } = await import("../../src/lib/db/providers.ts");
  const connection = await createProviderConnection({
    provider: "glm",
    authType: "apikey",
    name: "Lease demo",
    apiKey: "local-test",
    isActive: true,
    priority: 1,
    testStatus: "active",
    providerSpecificData: {},
  });
  const managed = await createApiKey("lease-test", "test", ["lease:exclusive"], {
    allowedConnections: [connection.id],
  });
  db.prepare(
    "INSERT INTO provider_connections(id,provider,auth_type,name,api_key,priority,is_active,created_at,updated_at) VALUES(?,'glm','apikey','Lease demo','local-test',1,1,datetime('now'),datetime('now'))"
  ).run(connection.id);
  db.prepare(
    "INSERT INTO api_keys(id,name,key,created_at,scopes,allowed_connections) VALUES(?,'lease-test',?,datetime('now'),?,?)"
  ).run(
    managed.id,
    managed.key,
    JSON.stringify(["lease:exclusive"]),
    JSON.stringify([connection.id])
  );
  const headers = {
    authorization: "Bearer " + managed.key,
    "x-omniroute-lease-owner": "vlo_" + "a".repeat(43),
  };
  const lease = (v, n = 200, h = headers) => pair("v1/session-leases", "POST", n, v, {}, h);
  const acquire = { action: "acquire", model: "glm/glm-4.6" };
  await lease({}, 400);
  await lease(acquire, 415, { ...headers, "content-type": "text/plain" });
  await lease(acquire, 400, { authorization: headers.authorization });
  await lease(acquire, 400, { ...headers, "x-omniroute-lease-owner": "bad" });
  await lease({ ...acquire, model: "cgpt-web/test" }, 410);
  assert.equal((await lease(acquire)).generation, 1);
  assert.equal((await lease(acquire)).generation, 1);
  await lease({ action: "status", generation: 1 });
  await lease({ action: "renew", generation: 1 });
  await lease({ action: "renew", generation: 2 }, 409);
  const second = { ...headers, "x-omniroute-lease-owner": "vlo_" + "b".repeat(43) };
  const busy = await call("v1/session-leases", "POST", acquire, second);
  assert.equal(busy.status, 429);
  assert.equal((await busy.json()).retryAfter, Number(busy.headers.get("retry-after")));
  await lease({ action: "status", generation: 1 }, 409, second);
  await lease({ action: "release", generation: 1, reason: "CLIENT_CANCELLED" });
  await lease({ action: "release", generation: 1 });
  await lease({ action: "status", generation: 1 }, 409);
  assert.equal((await lease(acquire)).generation, 2);
  const blocked = await call(
    "v1/chat/completions",
    "POST",
    { model: acquire.model, messages: [] },
    { ...headers, "x-omniroute-lease-generation": "1" }
  );
  assert.equal(blocked.status, 409);
  assert.equal((await blocked.json()).error.code, "LEASE_FENCE_STALE");
  await lease({ action: "release", generation: 2 });
  assert.equal((await lease(acquire)).generation, 3);
  for (const store of [ref, db]) {
    const active = store
      .prepare("SELECT lease_owner_hash FROM exclusive_connection_leases WHERE state='ACTIVE'")
      .get();
    assert.equal(
      active.lease_owner_hash,
      createHash("sha256").update(headers["x-omniroute-lease-owner"]).digest("hex")
    );
    store
      .prepare("UPDATE exclusive_connection_leases SET expires_at=? WHERE state='ACTIVE'")
      .run(new Date(Date.now() - 5000).toISOString());
  }
  await lease({ action: "renew", generation: 3 }, 409);
  assert.equal((await lease(acquire)).generation, 4);
  await lease({ action: "release", generation: 4 });
  const race = await Promise.all(
    [headers, second].map((h) => call("v1/session-leases", "POST", acquire, h))
  );
  assert.deepEqual(race.map((r) => r.status).sort(), [200, 429]);
  assert.equal(
    db.prepare("SELECT count(*) n FROM exclusive_connection_leases WHERE state='ACTIVE'").get().n,
    1
  );
  const picker = "services/dario/admin/import-from-omniroute";
  await pair(picker, "GET", 200);
  const claude = await createProviderConnection({
    provider: "claude",
    authType: "oauth",
    name: "Local OAuth",
    accessToken: "fixture-a",
    refreshToken: "fixture-b",
    isActive: true,
    providerSpecificData: { organizationType: "team" },
  });
  db.prepare(
    "INSERT INTO provider_connections(id,provider,auth_type,name,access_token,refresh_token,is_active,created_at,updated_at,provider_specific_data) VALUES(?,'claude','oauth','Local OAuth','fixture-a','fixture-b',1,datetime('now'),datetime('now'),?)"
  ).run(claude.id, JSON.stringify({ organizationType: "team" }));
  const result = await pair(picker, "GET", 200);
  assert.equal(result.connections.length, 1);
  assert.ok(!JSON.stringify(result).includes("fixture-"));
  const observation = "settings/proxies/operator-egress";
  delete process.env.PROXY_OPERATOR_EGRESS_ENABLED;
  await pair(observation, "POST", 404, {});
  const route = "telegram/update";
  delete process.env.TELEGRAM_BOT_TOKEN;
  await pair(route, "POST", 503, {});
  const { privateKey, publicKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
  const jwk = { ...publicKey.export({ format: "jwk" }), kid: "local", alg: "RS256", use: "sig" };
  let pending,
    exchanges = 0;
  const sent = [];
  const server = createServer(async (req, res) => {
    let raw = "";
    for await (const c of req) raw += c;
    res.setHeader("content-type", "application/json");
    if (req.url === "/auth.openai.com/.well-known/jwks.json")
      return res.end(JSON.stringify({ keys: [jwk] }));
    if (req.url === "/api.openai.com/v1/responses") {
      const v = JSON.parse(raw);
      assert.equal(req.headers.authorization, "Bearer test-access");
      assert.equal(v.stream, true);
      assert.equal(v.store, false);
      assert.equal(v.input[0].type, "additional_tools");
      assert.equal(v.input[1].role, "developer");
      assert.equal(v.temperature, undefined);
      res.setHeader("content-type", "text/event-stream");
      const delta = Buffer.from(
        'event: response.output_text.delta\r\ndata: {"delta":"привет"}\r\n\r\n'
      );
      const split = delta.indexOf("п") + 1;
      res.write(delta.subarray(0, split));
      res.write(delta.subarray(split));
      if (v.input[1].content === "cancel") return;
      return res.end(
        'data: {"type":"response.completed","response":{"id":"demo-result","output":[]}}\n\n'
      );
    }
    if (req.url === "/api.openai.com/v1/models")
      return res.end(
        JSON.stringify({
          models: [
            { slug: "demo", visibility: "list" },
            { slug: "private", visibility: "hidden" },
          ],
        })
      );
    if (req.url === "/auth.openai.com/api/accounts/oauth/token") {
      exchanges++;
      const params = new URLSearchParams(raw);
      assert.equal(params.get("grant_type"), "authorization_code");
      assert.equal(
        createHash("sha256").update(params.get("code_verifier")).digest("base64url"),
        pending.get("code_challenge")
      );
      assert.equal(params.get("redirect_uri"), pending.get("redirect_uri"));
      const now = Math.floor(Date.now() / 1000);
      const jwt = [
        { alg: "RS256", kid: "local" },
        {
          aud: params.get("client_id"),
          sub: "local-user",
          iss: "https://auth.openai.com",
          iat: now,
          exp: now + 3600,
          nonce: params.get("code") === "wrong" ? "invalid" : pending.get("nonce"),
        },
      ]
        .map((v) => Buffer.from(JSON.stringify(v)).toString("base64url"))
        .join(".");
      return res.end(
        JSON.stringify({
          token_type: "Bearer",
          access_token: "test-access",
          refresh_token: "test-refresh",
          id_token:
            jwt + "." + sign("RSA-SHA256", Buffer.from(jwt), privateKey).toString("base64url"),
          expires_in: 3600,
          scope: "openid chatgpt.tokens.use.direct",
        })
      );
    }
    if (req.url === "/v1/chat/completions") {
      const body = JSON.parse(raw);
      return res.end(
        JSON.stringify({
          model: "demo",
          choices: [
            {
              index: 0,
              message: { role: "assistant", content: "echo " + body.messages[0].content },
              finish_reason: "stop",
            },
          ],
          usage: { prompt_tokens: 10, completion_tokens: 2 },
        })
      );
    }
    if (req.url.endsWith("/sendMessage")) sent.push(JSON.parse(raw));
    res.end(JSON.stringify({ ok: true }));
  });
  const sockets = new WebSocketServer({ server });
  const fileBytes = Buffer.from([0xff, 0, 0x81, 0x1e]);
  let finishStream;
  sockets.on("connection", (ws, req) => {
    assert.equal(req.headers.authorization, "Key local-fal");
    ws.on("message", (data, binary) => {
      if (binary) {
        assert.equal(req.url, "/fal.run/demo/app/realtime");
        const prompt = decode(data).prompt;
        ws.send(
          encode(
            prompt === "file"
              ? {
                  image: { content_type: "image/png", file_name: "output.png", content: fileBytes },
                }
              : { echo: prompt }
          )
        );
      } else {
        assert.equal(req.url, "/ws.fal.run/demo/app");
        const message = JSON.parse(data.toString());
        if (message.prompt === "stream") {
          ws.send(
            JSON.stringify({
              type: "start",
              request_id: "part",
              status: 200,
              headers: { "Content-Type": "text/event-stream" },
            })
          );
          const frame = Buffer.from('event: progress\r\ndata: {"text":"мир"}\r\n\r\n');
          const i = frame.indexOf("м") + 1;
          ws.send(frame.subarray(0, i));
          ws.send(frame.subarray(i));
          finishStream = () =>
            ws.send(JSON.stringify({ type: "end", request_id: "part", status: 200 }));
          return;
        }
        if (message.prompt === "file") {
          ws.send(
            JSON.stringify({
              type: "start",
              request_id: "file",
              status: 200,
              headers: {
                "content-type": "image/png",
                "content-disposition": 'attachment; filename="output.png"',
              },
            })
          );
          ws.send(fileBytes);
          ws.send(JSON.stringify({ type: "end", request_id: "file", status: 200 }));
          return;
        }
        ws.send(
          JSON.stringify({
            type: "start",
            status: 200,
            request_id: "test",
            headers: { "content-type": "application/json" },
          })
        );
        ws.send(Buffer.from(JSON.stringify({ echo: message.prompt })));
        ws.send(JSON.stringify({ type: "end", status: 200, request_id: "test" }));
      }
    });
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  try {
    const port = server.address().port;
    const vars = {
      PROXY_OPERATOR_EGRESS_ENABLED: "true",
      PROXY_POOL_EGRESS_OBSERVATION: "true",
      MEDIA_FIXTURE_PORT: String(port),
      TELEGRAM_BOT_TOKEN: "12345:" + crypto.randomUUID(),
      TELEGRAM_WEBHOOK_SECRET: crypto.randomUUID(),
      TELEGRAM_USER_ALLOWLIST_ENABLED: "true",
      TELEGRAM_ALLOWED_USER_IDS: "42",
      TELEGRAM_DEFAULT_MODEL: "tgdemo/demo",
      TELEGRAM_INITDATA_ANTI_REPLAY: "true",
    };
    Object.assign(process.env, vars);
    const { db: tg, origin, cookie } = await start(vars);
    const authPath = "oauth/chatgpt/session";
    const management = await createApiKey("ChatGPT fixture", "test", ["manage"]);
    tg.prepare(
      "INSERT INTO api_keys(id,name,key,created_at,scopes) VALUES(?,'management',?,datetime('now'),?)"
    ).run(management.id, management.key, JSON.stringify(["manage"]));
    const auth = {
      origin,
      host: new URL(origin).host,
      authorization: "Bearer " + management.key,
      cookie: "",
    };
    await pair(authPath, "POST", 200, { action: "status", state: "absent" }, {}, auth);
    await pair(authPath, "POST", 400, { action: "start", port: 20 }, {}, auth);
    await pair(authPath, "POST", 200, { action: "start", port: 3020 }, {}, auth);
    await pair(
      authPath,
      "POST",
      400,
      { action: "start", port: 3020, connectionId: "absent" },
      {},
      auth
    );
    await pair(
      authPath,
      "POST",
      400,
      { action: "complete", state: "absent", code: "unused" },
      {},
      auth
    );
    await pair(authPath, "POST", 200, { action: "cancel", state: "absent" }, {}, auth);
    const login = async (v, n = 200, headers = { cookie, origin }) => {
      const r = await call(authPath, "POST", v, headers);
      const body = await r.json();
      assert.equal(r.status, n, JSON.stringify(body));
      return body;
    };
    await login({ action: "start", port: 3020 }, 403, { cookie });
    const begin = async () => {
      const data = await login({ action: "start", port: 3020 });
      pending = new URL(data.authUrl).searchParams;
      assert.equal(pending.get("code_challenge_method"), "S256");
      assert.equal(pending.get("state"), data.state);
      assert.equal((await login({ action: "status", state: data.state })).phase, "pending");
      assert.equal(
        (await login({ action: "status", state: data.state }, 200, auth)).phase,
        "expired"
      );
      return data.state;
    };
    let state = await begin();
    assert.equal((await login({ action: "cancel", state })).phase, "expired");
    state = await begin();
    await login({ action: "complete", state, code: "wrong", clientId: "oaiapp_local" }, 400);
    assert.equal((await login({ action: "status", state })).phase, "failed");
    state = await begin();
    const finish = {
      action: "complete-url",
      state,
      callbackUrl:
        pending.get("redirect_uri") + "?state=" + state + "&code=ok&client_id=oaiapp_local",
    };
    await login({ ...finish, callbackUrl: finish.callbackUrl + "&state=duplicate" }, 400);
    assert.deepEqual(await login(finish), { success: true, planAuthorized: true });
    await login(finish, 400);
    assert.equal(exchanges, 2);
    const saved = tg
      .prepare(
        "SELECT id,access_token,refresh_token,id_token FROM provider_connections WHERE provider='chatgpt'"
      )
      .get();
    for (const name of ["access_token", "refresh_token", "id_token"])
      assert.ok(saved[name].startsWith("enc:v1:"));
    const discovered = tg
      .prepare("SELECT value FROM key_value WHERE namespace='syncedAvailableModels' AND key=?")
      .get("chatgpt:" + saved.id);
    assert.deepEqual(
      JSON.parse(discovered.value).map((m) => m.id),
      ["demo"]
    );
    const direct = {
      model: "chatgpt/demo",
      input: [{ role: "system", content: "local" }],
      temperature: 0.7,
      tools: [{ type: "function", name: "test", parameters: { type: "object" } }],
    };
    const response = await call("v1/responses", "POST", direct);
    assert.deepEqual(await response.json(), { id: "demo-result", output: [] });
    const streamed = await call("v1/responses", "POST", { ...direct, stream: true });
    assert.match(await streamed.text(), /response.completed/);
    assert.equal(
      (await call("v1/responses", "POST", { ...direct, tools: [{ type: "unsupported" }] })).status,
      400
    );
    // Direct Codex-style clients can reuse their socket. A key is checked
    // again for every turn, including turns after an active key was revoked.
    const wsOrigin = origin.replace(/^http/, "ws");
    const deniedWs = new WebSocket(wsOrigin + "/v1/responses", {
      headers: { authorization: "Bearer invalid" },
    });
    assert.match((await once(deniedWs, "error"))[0].message, /401/);
    for (const path of ["/v1/responses", "/api/v1/responses"]) {
      const ws = new WebSocket(wsOrigin + path, { headers: { authorization: auth.authorization } });
      const messages = [];
      ws.on("message", (raw) => messages.push(JSON.parse(raw.toString())));
      const next = async () => {
        if (!messages.length) await once(ws, "message", { signal: AbortSignal.timeout(8000) });
        return messages.shift();
      };
      const send = (frame) => ws.send(JSON.stringify(frame));
      try {
        await once(ws, "open");
        send({ type: "unknown" });
        assert.equal((await next()).status, 400);
        for (const create of [
          { type: "response.create", ...direct },
          { type: "response.create", response: direct },
        ]) {
          send(create);
          assert.deepEqual(await next(), { type: "response.output_text.delta", delta: "привет" });
          assert.deepEqual(await next(), {
            type: "response.completed",
            response: { id: "demo-result", output: [] },
          });
        }
        send({
          type: "response.create",
          ...direct,
          input: [{ role: "system", content: "cancel" }],
        });
        assert.equal((await next()).type, "response.output_text.delta");
        send({ type: "response.cancel" });
        assert.equal((await next()).type, "response.cancelled");
        tg.prepare("UPDATE api_keys SET is_active=0 WHERE id=?").run(management.id);
        send({ type: "response.create", ...direct });
        const error = await next();
        assert.ok([401, 403].includes(error.status), JSON.stringify(error));
        assert.ok(!JSON.stringify(error).includes(management.key));
      } finally {
        tg.prepare("UPDATE api_keys SET is_active=1 WHERE id=?").run(management.id);
        ws.terminate();
      }
    }
    const observe = (members, status = 200, refusals = []) =>
      pair(observation, "POST", status, { version: 1, members, refusals });
    const now = new Date().toISOString(),
      host = "203.0.113.44",
      member = { host, port: 8091, observedAt: now, addresses: ["198.51.100.14"] };
    await pair(observation, "POST", 400, "{");
    await observe([], 400);
    await observe([{ ...member, host: "127.0.0.1" }], 400);
    await observe([{ ...member, addresses: ["192.168.2.1"] }], 400);
    await observe([{ ...member, observedAt: new Date(Date.now() + 600000).toISOString() }], 400);
    await observe([member], 400, [
      { host, port: 8091, entry: "http://" + host + ":8091", observedAt: now, reason: "invalid" },
    ]);
    for (const db of [tg, ref]) {
      assert.equal(db.prepare("SELECT count(*) AS n FROM proxy_operator_egress").get().n, 0);
      db.prepare(
        "INSERT INTO proxy_registry(id,type,host,port,name) VALUES('observed','http',?,8091,'observed')"
      ).run(host);
      db.prepare(
        "INSERT INTO proxy_assignments(scope,scope_id,proxy_id) VALUES('global','__global__','observed')"
      ).run();
      db.prepare(
        "INSERT INTO proxy_logs(id,timestamp,proxy_host,proxy_port,egress_ip) VALUES('observation',?,?,8091,'198.51.100.9')"
      ).run(new Date(Date.now() - 30000).toISOString(), host);
    }
    await observe([{ ...member, port: 9000 }]);
    await observe([{ ...member, addresses: ["2001:db8:42::abcd", "2001:db8:42::1", "127.0.0.1"] }]);
    await observe([{ ...member, observedAt: new Date(Date.now() - 20000).toISOString() }]);
    const view = await pair(
      "settings/proxies/pool/member-egress",
      "GET",
      200,
      undefined,
      {},
      {},
      "?scope=global"
    );
    assert.equal(view.members[0].egressIp, "v6:2001:db8:42:0");
    assert.equal(view.members[0].source, "operator");
    for (const database of [tg, ref])
      database.prepare("DELETE FROM proxy_assignments WHERE proxy_id='observed'").run();
    const hook = { "x-telegram-bot-api-secret-token": vars.TELEGRAM_WEBHOOK_SECRET };
    const webhook = (from, text) => ({
      message: { from: { id: from }, chat: { id: 42 }, text, message_id: 1 },
    });
    await pair(route, "POST", 400, "{");
    await pair(route, "POST", 400, { message: 1 });
    await pair(route, "POST", 401, {});
    await pair(route, "POST", 200, { update_id: 12 }, {}, hook);
    await pair(route, "POST", 200, webhook(7, "/start"), {}, hook);
    await pair(route, "POST", 400, { initData: "invalid", message: " " });
    await pair(route, "POST", 401, { initData: "invalid", message: "ping" });
    function signed(id) {
      const input = {
        auth_date: String(Math.floor(Date.now() / 1000)),
        user: JSON.stringify({ id }),
      };
      const secret = createHmac("sha256", "WebAppData").update(vars.TELEGRAM_BOT_TOKEN).digest();
      input.hash = createHmac("sha256", secret)
        .update(
          Object.entries(input)
            .map(([k, v]) => k + "=" + v)
            .join("\n")
        )
        .digest("hex");
      return new URLSearchParams(input).toString();
    }
    await pair(route, "POST", 403, { initData: signed(7), message: "ping" });
    const add = async (path, b) => {
      const r = await call(path, "POST", b);
      assert.equal(r.status, 201);
      return r.json();
    };
    const { node } = await add("provider-nodes", {
      name: "telegram local",
      prefix: "tgdemo",
      apiType: "chat",
      baseUrl: "http://127.0.0.1:" + port + "/v1",
    });
    await add("providers", { provider: node.id, name: "local", apiKey: crypto.randomUUID() });
    const mini = { initData: signed(42), message: "ping" };
    const handshake = await (await call("v1/ws?handshake=1")).json();
    assert.equal(handshake.live.sameOrigin, true);
    const liveUrl = origin.replace(/^http/, "ws") + handshake.live.path;
    const rejected = new WebSocket(liveUrl);
    assert.match((await once(rejected, "error"))[0].message, /401/);
    const live = new WebSocket(liveUrl, { headers: { cookie } });
    const events = [];
    live.on("message", (raw) => events.push(JSON.parse(String(raw))));
    const waitFor = async (predicate) => {
      for (let i = 0; i < 100 && !events.some(predicate); i++)
        await new Promise((r) => setTimeout(r, 20));
      assert.ok(events.some(predicate), JSON.stringify(events));
    };
    await waitFor((v) => v.type === "welcome");
    live.send(JSON.stringify({ type: "subscribe", channels: ["requests"] }));
    live.send(JSON.stringify({ type: "ping" }));
    await waitFor((v) => v.type === "pong");
    const miniReply = await call(route, "POST", mini, {});
    assert.deepEqual(await miniReply.json(), { ok: true, reply: "echo ping" });
    await waitFor((v) => v.event === "request.completed");
    const frames = events.filter((v) => v.type === "event");
    assert.deepEqual(
      frames.map((v) => v.event),
      ["request.started", "request.completed"]
    );
    assert.equal(frames[0].data.id, frames[1].data.id);
    assert.equal(frames[0].data.model, "demo");
    assert.ok(!JSON.stringify(frames).includes("ping"));
    live.close();
    assert.equal((await call(route, "POST", mini, {})).status, 401);
    for (const text of ["/start", "/help", "question"])
      assert.equal((await call(route, "POST", webhook(42, text), hook)).status, 200);
    for (let i = 0; i < 100 && sent.length < 3; i++) await new Promise((r) => setTimeout(r, 30));
    assert.equal(sent.length, 3);
    assert.ok(sent.some((x) => x.text.includes("startapp=miniapp")));
    assert.ok(sent.some((x) => x.text === "echo question" && x.reply_to_message_id === 1));
    assert.equal(tg.prepare("SELECT COUNT(*) n FROM api_keys WHERE name='telegram:42'").get().n, 1);
    await pair("v1/fal/jobs/[id]", "POST", 404, {}, { id: "missing" });
    tg.exec(
      "INSERT INTO key_value VALUES ('feature_flags','FAL_NATIVE_ENABLED','true');INSERT INTO provider_connections(id,provider,api_key,auth_type,created_at,updated_at) VALUES('fal-demo','fal-ai','local-fal','apikey',datetime('now'),datetime('now'))"
    );
    const schema = {
      type: "object",
      properties: { prompt: { type: "string" } },
      required: ["prompt"],
    };
    const reg = await call("providers/fal-demo/fal", "PUT", {
      endpoint_id: "demo/app",
      openapi: {
        openapi: "3.0.1",
        "x-fal-realtime": { path: "/realtime", input_schema: schema },
        paths: {
          "/demo/app": { post: { requestBody: { content: { "application/json": { schema } } } } },
        },
      },
    });
    assert.equal((await reg.json()).capabilities.transports.realtime, true);
    tg.prepare(
      "INSERT INTO api_keys(id,name,key,created_at) VALUES('fal-other','other','other-local',datetime('now'))"
    ).run();
    process.env.FAL_NATIVE_ENABLED = "true";
    const falConnection = await createProviderConnection({
      provider: "fal-ai",
      authType: "apikey",
      name: "Local Fal",
      apiKey: "local-fal",
      isActive: true,
      priority: 1,
      testStatus: "active",
      providerSpecificData: {},
    });
    const { saveFalJob } = await import("../../src/lib/db/fal.ts");
    const { registerFalRealtime, removeFalRealtime } =
      await import("../../src/lib/fal/realtime.ts");
    for (const transport of ["realtime", "http-websocket"]) {
      const stream = await call("v1/fal/run", "POST", {
        endpoint_id: "demo/app",
        transport,
        input: { prompt: "one" },
      });
      assert.equal(stream.status, 200);
      const job = "v1/fal/jobs/" + stream.headers.get("x-request-id");
      const reader = stream.body.pipeThrough(new TextDecoderStream()).getReader();
      async function expect(text) {
        let all = "";
        while (!all.includes(text)) {
          const { value, done } = await reader.read();
          assert.equal(done, false, all);
          all += value;
        }
        return all;
      }
      await expect('"echo":"one"');
      assert.equal((await call(job, "POST", { input: { prompt: 42 } })).status, 400);
      assert.equal(
        (
          await call(
            job,
            "POST",
            { input: { prompt: "bad" } },
            { authorization: "Bearer other-local" }
          )
        ).status,
        404
      );
      const id = stream.headers.get("x-request-id");
      const received = [];
      saveFalJob({
        id,
        endpoint: "demo/app",
        owner: "dashboard",
        connectionId: falConnection.id,
        kind: "inference",
        createdAt: Date.now(),
        transport,
        status: transport === "realtime" ? "REALTIME" : "HTTP_WEBSOCKET",
      });
      registerFalRealtime(id, { send: (input) => received.push(input), close() {} }, (v) => v);
      const next = await pair(
        "v1/fal/jobs/[id]",
        "POST",
        200,
        { input: { prompt: "two" } },
        { id }
      );
      removeFalRealtime(id);
      assert.deepEqual(received, [{ prompt: "two" }]);
      assert.equal(next.status, transport === "realtime" ? "REALTIME" : "HTTP_WEBSOCKET");
      await expect('"echo":"two"');
      if (transport === "http-websocket") {
        assert.equal((await call(job, "POST", { input: { prompt: "stream" } })).status, 200);
        const first = await expect('{"text":"мир"}');
        assert.match(first, /event: progress\n/);
        assert.equal((await call(job, "POST", { input: { prompt: "too soon" } })).status, 409);
        finishStream();
        const last = await expect("event: http-end");
        assert.ok(!last.includes('"partial"'));
      }
      assert.equal((await call(job, "POST", { input: { prompt: "file" } })).status, 200);
      const output = await expect("?artifact=");
      const artifact = output
        .match(/\/api\/v1\/fal\/jobs\/[a-f0-9-]+\?artifact=[a-f0-9-]+/)[0]
        .slice(5);
      if (transport === "realtime") assert.ok(output.includes(fileBytes.toString("base64")));
      assert.equal((await call(job + "?artifact=expired")).status, 410);
      assert.equal(
        (await call(artifact, "GET", undefined, { authorization: "Bearer other-local" })).status,
        404
      );
      const download = await call(artifact);
      assert.equal(download.status, 200);
      assert.equal(download.headers.get("content-type"), "image/png");
      assert.equal(
        download.headers.get("content-disposition"),
        'attachment; filename="output.png"'
      );
      assert.equal(download.headers.get("cache-control"), "private, no-store");
      assert.deepEqual(Buffer.from(await download.arrayBuffer()), fileBytes);
      assert.equal((await (await call(job, "DELETE")).json()).status, "CLOSED");
      assert.equal((await call(job, "POST", { input: { prompt: "three" } })).status, 410);
      await reader.cancel();
    }
    assert.equal(
      tg.prepare("SELECT count(*) n FROM usage_history WHERE provider='fal-ai'").get().n,
      7
    );
  } finally {
    for (const ws of sockets.clients) ws.terminate();
    sockets.close();
    server.close();
    server.closeAllConnections();
  }
}
