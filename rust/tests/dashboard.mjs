// End-to-end test against either server, with an isolated SQLite database.
import { strict as assert } from "node:assert";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, rm, writeFile, readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const data = await mkdtemp(join(tmpdir(), "omniroute-rs-test-"));
const mockTunnel = join(data, "cloudflared-fixture");
if (process.platform !== "win32")
  await writeFile(
    mockTunnel,
    "#!/bin/sh\necho 'https://local-fixture.trycloudflare.com' >&2\nexec /bin/sleep 60\n",
    { mode: 0o700 }
  );
const password = randomBytes(24).toString("hex");
let hits = 0;
let offered = [{ id: "synced" }];
import * as cloudSync from "./cloud.mjs";
const native = process.argv.includes("--native");
let responseRouteRequest;
const mock = createServer(async (req, res) => {
  if (req.url.startsWith("/cloud/"))
    return cloudSync.serve(req, res).catch((e) => {
      console.error(e);
      res.writeHead(500);
      res.end();
    });
  hits++;
  if (req.method === "GET" && req.url === "/v1/models") {
    res.writeHead(200, { "Content-Type": "application/json" });
    return res.end(JSON.stringify({ data: offered }));
  }
  let body = "";
  for await (const chunk of req) body += chunk;
  if (req.url === "/hook") {
    assert.match(req.headers["x-webhook-signature"], /^sha256=[0-9a-f]{64}$/);
    assert.equal(JSON.parse(body).event, "test.ping");
    res.writeHead(204);
    return res.end();
  }
  const parsed = JSON.parse(body);
  if (parsed.model === "response-route") responseRouteRequest = { path: req.url, ...parsed };
  if (parsed.model === "relay") {
    const isSummary = parsed.messages.at(-1).content.startsWith("Summarize this conversation");
    const resumed = parsed.messages.some(
      (m) =>
        m.role === "system" &&
        m.content.includes("<session_summary>private &lt;fixture&gt;</session_summary>")
    );
    const content = isSummary
      ? JSON.stringify({ summary: "private <fixture>", taskProgress: "done" })
      : resumed
        ? "resumed"
        : "fresh";
    res.writeHead(200, { "content-type": "application/json" });
    return res.end(JSON.stringify({ choices: [{ message: { role: "assistant", content } }] }));
  }
  if (parsed.model === "unavailable") {
    res.writeHead(503, { "content-type": "application/json" });
    return res.end(JSON.stringify({ error: "temporary test failure" }));
  }
  if (parsed.model === "rotation") {
    res.writeHead(200, { "content-type": "application/json" });
    const content = req.headers.authorization === "Bearer upstream-test" ? "first" : "second";
    return res.end(JSON.stringify({ choices: [{ message: { role: "assistant", content } }] }));
  }
  if (parsed.messages?.at(-1)?.content === "A2A cancel fixture") await delay(1500);
  if (parsed.tools?.[0]?.function?.name === "pictureSize") {
    try {
      const [system, user, assistant, tool] = parsed.messages;
      assert.equal(system.content, "Answer briefly");
      assert.equal(parsed.tools[0].function.parameters.type, "object");
      assert.equal(user.content[1].image_url.url, "data:image/png;base64,iVBORw==");
      assert.equal(assistant.tool_calls[0].id, tool.tool_call_id);
      assert.equal(tool.role, "tool");
    } catch (e) {
      res.writeHead(400);
      return res.end(String(e));
    }
    const call = {
      index: 0,
      id: "size",
      type: "function",
      function: { name: "pictureSize", arguments: '{"n":2}' },
    };
    const usage = { prompt_tokens: 5, completion_tokens: 9, total_tokens: 14 };
    if (parsed.stream) {
      res.writeHead(200, { "content-type": "text/event-stream" });
      for (const part of [
        {
          choices: [
            {
              delta: {
                tool_calls: [{ ...call, function: { ...call.function, arguments: '{"n":' } }],
              },
            },
          ],
        },
        {
          choices: [
            {
              delta: { tool_calls: [{ index: 0, function: { arguments: "2}" } }] },
              finish_reason: "tool_calls",
            },
          ],
        },
        { choices: [], usage },
      ])
        res.write("data: " + JSON.stringify(part) + "\n\n");
      return res.end("data: [DONE]\n\n");
    }
    res.writeHead(200, { "content-type": "application/json" });
    return res.end(
      JSON.stringify({
        choices: [
          { message: { role: "assistant", tool_calls: [call] }, finish_reason: "tool_calls" },
        ],
        usage,
      })
    );
  }
  if (parsed.stream) {
    res.writeHead(200, { "content-type": "text/event-stream" });
    res.write('data: {"choices":[{"delta":{"content":"hi"}}]}\n\n');
    res.end('data: {"choices":[{"delta":{},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n');
    return;
  }
  res.writeHead(200, { "Content-Type": "application/json" });
  res.end(
    JSON.stringify({
      model: parsed.model,
      ...(parsed.model === "filtered"
        ? { echo: { temperature: parsed.temperature, top_p: parsed.top_p } }
        : {}),
      ...(parsed.model === "response-route"
        ? parsed.messages
          ? {
              choices: [
                { message: { role: "assistant", content: "compact reply" }, finish_reason: "stop" },
              ],
            }
          : { echoInput: parsed.input, echoMessages: parsed.messages }
        : {}),
      ...(parsed.model === "with-headers"
        ? {
            choices: [
              {
                message: { role: "assistant", content: req.headers["x-local-model"] },
                finish_reason: "stop",
              },
            ],
          }
        : {}),
      ...(parsed.model === "synced"
        ? { choices: [{ message: { role: "assistant", content: "hi" }, finish_reason: "stop" }] }
        : {}),
      path: req.url,
      usage: { prompt_tokens: 10, completion_tokens: 3 },
      authenticated: req.headers.authorization === "Bearer upstream-test",
    })
  );
});
mock.listen(0, "127.0.0.1");
await once(mock, "listening");
async function unusedPort() {
  const s = createServer();
  s.listen(0, "127.0.0.1");
  await once(s, "listening");
  const port = s.address().port;
  s.close();
  return String(port);
}
const port = await unusedPort();
const root = "http://127.0.0.1:" + port;
function start() {
  if (native)
    return spawn(process.env.RUST_BINARY || "target/debug/omniroute", ["--server"], {
      stdio: "inherit",
      env: {
        PATH: process.env.PATH,
        OMNIROUTE_ALLOW_PRIVATE_PROVIDER_URLS: "true",
        ARENA_ELO_SYNC_ENABLED: "false",
        OPENROUTER_PROVIDER_STATS_ENABLED: "false",
        API_PORT: port,
        HOME: data,
        DATA_DIR: data,
        INITIAL_PASSWORD: password,
        OMNIROUTE_MCP_SCOPES: "*",
        CLAUDE_OAUTH_CLIENT_ID: "local-test",
        REQUIRE_API_KEY: "true",
        OMNIROUTE_ENV_DIR: data,
        OMNIROUTE_CLOUDFLARED: mockTunnel,
        CLOUD_URL: "http://127.0.0.1:" + mock.address().port + "/cloud",
        CLOUD_SYNC_TOKEN: "test-cloud",
        CORS_ORIGIN: "https://client.example",
      },
    });
  return spawn(process.execPath, ["scripts/rust-dev.mjs"], {
    stdio: "inherit",
    env: {
      ...process.env,
      PORT: port,
      OMNIROUTE_RUST_PORT: "0",
      DATA_DIR: data,
      INITIAL_PASSWORD: password,
      JWT_SECRET: randomBytes(32).toString("hex"),
      STORAGE_ENCRYPTION_KEY: randomBytes(32).toString("hex"),
      REQUIRE_API_KEY: "false",
      NEXT_TELEMETRY_DISABLED: "1",
    },
  });
}
let child = start(),
  finished = once(child, "exit");
async function ready() {
  for (let i = 0; i < 300; i++) {
    if (child.exitCode !== null) throw Error("Server exited");
    const r = await fetch(root + "/api/settings/require-login").catch(() => null);
    if (r?.ok) break;
    await delay(250);
  }
}
try {
  await ready();
  assert.equal((await fetch(root + "/api/providers")).status, 401);
  const wrong = await fetch(root + "/api/auth/login", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ password: "incorrect" }),
  });
  assert.equal(wrong.status, 401);
  assert.equal(wrong.headers.get("set-cookie"), null);
  const login = await fetch(root + "/api/auth/login", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ password }),
  });
  assert.equal(login.status, 200);
  assert.equal(login.headers.get("x-omniroute-backend"), "rust");
  const cookie = login.headers.get("set-cookie").split(";")[0];
  async function request(path, body, rust = true, method = body ? "POST" : "GET") {
    const r = await fetch(root + path, {
      method,
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify(body),
    });
    const content = await r.text();
    assert.ok(r.ok, path + " returned " + r.status + " " + content.slice(0, 200));
    if (rust) assert.equal(r.headers.get("x-omniroute-backend"), "rust", path);
    return JSON.parse(content);
  }
  assert.equal((await request("/api/auth/status")).authenticated, true);
  const { node } = await request("/api/provider-nodes", {
    name: "Local",
    prefix: "test",
    apiType: "chat",
    baseUrl: "http://127.0.0.1:" + mock.address().port + "/v1",
  });
  await request("/api/providers", { provider: node.id, name: "Mock", apiKey: "upstream-test" });
  const { connections } = await request("/api/providers");
  assert.equal(connections.length, 1);
  assert.equal(connections[0].apiKey, undefined);
  assert.equal((await request("/api/provider-nodes")).nodes[0].id, node.id);
  await request("/api/models/alias", { alias: "small", model: "test/model" }, true, "PUT");
  assert.equal((await request("/api/models/alias")).aliases.small, "test/model");
  await request("/api/models/alias?alias=small", undefined, true, "DELETE");
  const combo = await request("/api/combos", { name: "test-combo", models: ["test/model"] });
  assert.equal((await request("/api/combos")).combos[0].id, combo.id);
  const completion = await request("/v1/chat/completions", {
    model: combo.name,
    messages: [{ role: "user", content: "hello" }],
  });
  assert.deepEqual(completion, {
    usage: native
      ? {
          prompt_tokens: 10,
          completion_tokens: 3,
          total_tokens: 13,
          usage_evidence: {
            input: { source: "reported" },
            output: { source: "reported" },
            cacheRead: { source: "unknown" },
            cacheCreation: { source: "unknown" },
          },
        }
      : { prompt_tokens: 10, completion_tokens: 3 },
    model: "model",
    path: "/v1/chat/completions",
    authenticated: true,
  });
  const history = await request("/api/usage/history", undefined, false);
  assert.equal(history.totalPromptTokens, 10);
  assert.equal(history.totalCompletionTokens, 3);
  if (native) {
    assert.equal((await fetch(root + "/v1/models")).status, 401);
    const aliases = "/api/cli-tools/antigravity-mitm/alias";
    assert.equal((await fetch(root + aliases)).status, 401);
    const save = (tool, mappings) => request(aliases, { tool, mappings }, true, "PUT");
    await save("editor", { code: " test/model ", ignored: " " });
    await save("terminal", { other: "test/model" });
    assert.deepEqual((await request(aliases)).aliases, {
      editor: { code: { model: "test/model" } },
      terminal: { other: { model: "test/model" } },
    });
    await save("editor", {});
    assert.deepEqual((await request(aliases + "?tool=editor")).aliases, {});
    assert.deepEqual((await request(aliases + "?tool=terminal")).aliases, {
      other: { model: "test/model" },
    });
    assert.equal(
      (
        await fetch(root + "/api/oauth/kiro/import", {
          method: "POST",
          headers: { cookie, "content-type": "application/json" },
          body: JSON.stringify({ refreshToken: "  " }),
        })
      ).status,
      400
    );
    assert.equal((await request("/api/providers")).connections.length, 1);
    const filter = (data) => request("/api/settings/ip-filter", data, true, "PUT");
    await filter({ enabled: true, blacklist: ["127.0.0.0/8"] });
    assert.equal(
      (await fetch(root + "/v1/models", { headers: { cookie, "x-forwarded-for": "192.0.2.1" } }))
        .status,
      403
    );
    await filter({ mode: "whitelist", addWhitelist: "127.*.*.*" });
    assert.equal((await fetch(root + "/v1/models", { headers: { cookie } })).status, 200);
    await filter({ tempBan: { ip: "127.0.0.1", durationMs: 60000 } });
    assert.equal((await fetch(root + "/v1/models", { headers: { cookie } })).status, 403);
    await filter({ removeBan: "127.0.0.1", enabled: false });
    const key = await request("/api/keys", {
      name: "Test",
      allowedModels: ["test/*"],
      allowedConnections: [connections[0].id],
      maxRequestsPerMinute: 3,
    });
    assert.match(key.key, /^sk-/);
    assert.notEqual((await request("/api/keys")).keys[0].key, key.key);
    await (
      await import("./extensions.mjs")
    ).extensions({ request, root, data, cookie, key, connection: connections[0].id });
    const call = async (model) =>
      fetch(root + "/v1/chat/completions", {
        method: "POST",
        headers: { "content-type": "application/json", authorization: "Bearer " + key.key },
        body: JSON.stringify({ model, messages: [{ role: "user", content: "hello" }] }),
      });
    const before = hits;
    assert.equal((await call("other/model")).status, 403);
    await request("/api/keys/" + key.id, { allowedConnections: ["missing"] }, true, "PATCH");
    assert.equal((await call("test/model")).status, 403);
    assert.equal(hits, before);
    await request(
      "/api/keys/" + key.id,
      { allowedConnections: [connections[0].id] },
      true,
      "PATCH"
    );
    assert.deepEqual((await request("/api/pricing/sync")).sources, ["litellm"]);
    await request("/api/settings/models-dev", { action: "start" });
    assert.equal((await request("/api/settings/models-dev?action=status")).enabled, true);
    await request("/api/settings/models-dev", { action: "stop" });
    assert.equal((await request("/api/settings/models-dev?action=status")).enabled, false);
    await request("/api/pricing", { test: { model: { input: 1, output: 2 } } }, true, "PATCH");
    assert.equal((await request("/api/restart", {})).status, "restarting");
    await delay(200);
    await ready();
    assert.equal((await request("/api/auth/status")).authenticated, true);
    assert.equal((await request("/api/shutdown", {})).success, true);
    await finished;
    child = start();
    finished = once(child, "exit");
    await ready();
    const after = await call("test/model");
    assert.equal(after.status, 200);
    assert.equal((await after.json()).authenticated, true);
    assert.equal((await call("test/model")).status, 429);
    assert.equal((await request("/api/usage/history")).totalRequests, 2);
    assert.equal((await request("/api/usage/analytics")).summary.totalTokens, 26);
    assert.equal((await request("/api/usage/budget?apiKeyId=" + key.id)).dailyTotal, 0.000016);
    assert.equal((await request("/api/usage/call-logs")).length, 2);
    const path = "/api/providers/" + connections[0].id;
    assert.equal((await request(path + "/test", {})).valid, true);
    assert.equal((await request(path + "/sync-models", {})).syncedModels, 1);
    assert.equal(
      (await request("/api/synced-available-models?provider=" + node.id)).models[0].id,
      "synced"
    );
    const inbox = "/api/models/new";
    assert.deepEqual(await request(inbox), { totalUnseen: 0, groups: [] });
    offered.push({ id: "added" }, { id: "added" });
    await request(path + "/sync-models", {});
    const added = await request(inbox);
    assert.equal(added.totalUnseen, 1);
    assert.equal(added.groups[0].providerName, "Local");
    const [item] = added.groups[0].models;
    assert.equal(item.modelId, "added");
    assert(!item.isFree && Number.isFinite(Date.parse(item.firstSeenAt)));
    assert.equal(
      (await request(inbox + "/acknowledge", { models: [{ provider: node.id, modelId: "added" }] }))
        .acknowledged,
      1
    );
    offered = [{ id: "synced" }];
    await request(path + "/sync-models", {});
    offered.push({ id: "added" });
    await request(path + "/sync-models", {});
    assert.equal((await request(inbox)).totalUnseen, 0);
    offered = [{ id: "synced" }];
    const settings = await request(
      "/api/settings/system-prompt",
      { enabled: true, prompt: "Answer briefly" },
      true,
      "PUT"
    );
    assert.deepEqual(settings, { enabled: true, prefixPrompt: "", suffixPrompt: "Answer briefly" });
    const body = { model: "test/model", messages: [{ role: "user", content: "hello" }] };
    const translated = await request("/api/translator/translate", {
      body,
      step: "direct",
      targetFormat: "claude",
    });
    assert.equal(translated.result.max_tokens, 64000);
    assert.deepEqual(translated.result.messages[0].content, [{ type: "text", text: "hello" }]);
    await request(
      "/api/settings",
      { mcpEnabled: true, mcpTransport: "streamable-http" },
      true,
      "PATCH"
    );
    const rpc = {
      jsonrpc: "2.0",
      id: 1,
      method: "tools/call",
      params: { name: "omniroute_list_combos", arguments: {} },
    };
    const mcp = await request("/api/mcp/stream", rpc);
    assert.equal(JSON.parse(mcp.result.content[0].text).combos[0].id, combo.id);
    assert.equal((await request("/api/mcp/audit")).total, 1);
    const mcpStats = await request("/api/mcp/audit/stats");
    assert.equal(mcpStats.totalCalls, 1);
    assert.equal(mcpStats.successRate, 1);
    assert.deepEqual(mcpStats.topTools, [{ tool: "omniroute_list_combos", count: 1 }]);
    assert.equal((await request("/api/mcp/status")).activity.lastCallTool, "omniroute_list_combos");
    const consoleLog = await request("/api/logs/console?limit=1&component=dashboard");
    assert.equal(consoleLog.length, 1);
    assert.equal(consoleLog[0].component, "dashboard");
    assert.ok(consoleLog[0].message);
    assert.equal(consoleLog[0].message, consoleLog[0].msg);
    await (
      await import("./contracts.mjs")
    ).contracts({ request, root, cookie, provider: node.id, data });
    await (await import("./mcp.mjs")).check({ request, provider: node.id, data });
    await (
      await import("./handoff.mjs")
    ).check({ request, data, cookie, root, provider: node.id, connection: connections[0].id });
    await (await import("./stdio.mjs")).check({ data, request });
    await cloudSync.check({ request, root, cookie, data });
    await (
      await import("./model-options.mjs")
    ).check({ request, provider: node.id, hits: () => hits });
    await (await import("./cache.mjs")).check({ request, root, cookie, data, hits: () => hits });
    const faviconHits = hits;
    await request("/api/settings", { customFaviconUrl: root + "/icon.png" }, true, "PATCH");
    const blockedIcon = await fetch(root + "/api/settings/favicon", {
      headers: { cookie },
      redirect: "manual",
    });
    assert.equal(blockedIcon.headers.get("location"), "/favicon.svg");
    assert.equal(hits, faviconHits);
    const icon =
      "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAFgwJ/lbMcXwAAAABJRU5ErkJggg==";
    await request(
      "/api/settings",
      { mcpTransport: "sse", customFaviconBase64: icon, customFaviconUrl: "" },
      true,
      "PATCH"
    );
    const image = await fetch(root + "/api/settings/favicon", { headers: { cookie } });
    assert.equal(image.headers.get("content-type"), "image/png");
    assert.equal(Buffer.from(await image.arrayBuffer()).toString("base64"), icon.split(",")[1]);
    const stream = await fetch(root + "/api/mcp/sse", {
      headers: { cookie },
      signal: AbortSignal.timeout(5000),
    });
    const reader = stream.body.pipeThrough(new TextDecoderStream()).getReader();
    try {
      let buffer = "";
      async function event() {
        while (!buffer.includes("\n\n")) {
          const chunk = await reader.read();
          assert.ok(!chunk.done);
          buffer += chunk.value;
        }
        const end = buffer.indexOf("\n\n");
        const data = buffer.slice(0, end).match(/data: *(.*)/)[1];
        buffer = buffer.slice(end + 2);
        return data;
      }
      const endpoint = await event();
      assert.ok(endpoint.startsWith("/api/mcp/sse?sessionId="));
      const ack = await fetch(root + endpoint, {
        method: "POST",
        headers: { cookie, "content-type": "application/json" },
        body: JSON.stringify(rpc),
      });
      assert.equal(ack.status, 202);
      assert.deepEqual(JSON.parse(await event()), mcp);
    } finally {
      await reader.cancel();
    }
    const task = await request("/a2a", {
      jsonrpc: "2.0",
      id: 1,
      method: "message/send",
      params: body,
    });
    assert.equal(task.result.state, "completed");
    assert.equal((await request("/api/a2a/tasks/" + task.result.id)).task.state, "completed");
    await (await import("./a2a.mjs")).check({ root, cookie, request, provider: node.id });
    const reg = "/api/v1/registered-keys";
    const issue = { name: "tenant", provider: node.id, idempotencyKey: "once", hourlyBudget: 1 };
    assert.equal(
      (await fetch(root + reg, { headers: { authorization: "Bearer " + key.key } })).status,
      401
    );
    await request("/api/v1/providers/" + node.id + "/limits", { maxActiveKeys: 1 }, true, "PUT");
    const registered = await request(reg, issue);
    assert.match(registered.key, /^ork_/);
    const duplicate = await fetch(root + reg, {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify(issue),
    });
    assert.equal(duplicate.status, 409);
    const denied = await request("/api/v1/quotas/check?provider=" + node.id);
    assert.equal(denied.allowed, false);
    assert.equal(denied.errorCode, "MAX_ACTIVE_KEYS_EXCEEDED");
    assert.equal((await request(reg)).keys[0].key, undefined);
    const sendWithRegisteredKey = () =>
      fetch(root + "/v1/chat/completions", {
        method: "POST",
        headers: { authorization: "Bearer " + registered.key, "content-type": "application/json" },
        body: JSON.stringify(body),
      });
    assert.equal((await sendWithRegisteredKey()).status, 200);
    assert.equal((await sendWithRegisteredKey()).status, 429);
    await request(reg + "/" + registered.keyId + "/revoke", {});
    assert.equal((await sendWithRegisteredKey()).status, 401);
    const gemini = await request("/v1beta/models/test/synced:generateContent", {
      contents: [{ parts: [{ text: "hey" }] }],
    });
    assert.equal(gemini.candidates[0].content.parts[0].text, "hi");
    const ollama = await request("/api/chat", { ...body, model: "test/synced", stream: false });
    assert.equal(ollama.message.content, "hi");
    const streamed = await fetch(root + "/v1/api/chat", {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify({ ...body, stream: true }),
    });
    const chunks = (await streamed.text())
      .trim()
      .split("\n")
      .map((v) => JSON.parse(v));
    assert.equal(chunks[0].message.content, "hi");
    assert.equal(chunks.at(-1).done, true);
    const name = "pictureSize";
    const fn = { name, parameters: { type: "OBJECT" } };
    const gemBody = {
      tools: [{ functionDeclarations: [fn] }],
      contents: [
        { parts: [{ text: "look" }, { inlineData: { mimeType: "image/png", data: "iVBORw==" } }] },
        { role: "model", parts: [{ functionCall: { name, args: { n: 1 } } }] },
        { role: "user", parts: [{ functionResponse: { name, response: { ok: true } } }] },
      ],
    };
    const ollamaBody = {
      model: "test/synced",
      tools: [{ type: "function", function: { name, parameters: { type: "object" } } }],
      messages: [
        { role: "user", content: "look", images: ["iVBORw=="] },
        {
          role: "assistant",
          content: "",
          tool_calls: [{ function: { name, arguments: { n: 1 } } }],
        },
        { role: "tool", tool_name: name, content: "ok" },
      ],
    };
    for (const google of [true, false]) {
      const payload = google ? gemBody : ollamaBody;
      const path = "/v1beta/models/test/synced:";
      const result = await request(google ? path + "generateContent" : "/api/chat", {
        ...payload,
        stream: false,
      });
      const check = (v) => {
        if (google) {
          assert.deepEqual(v.candidates[0].content.parts[0].functionCall, {
            id: "size",
            name,
            args: { n: 2 },
          });
          assert.equal(v.usageMetadata.totalTokenCount, 14);
        } else {
          assert.deepEqual(v.message.tool_calls[0].function, {
            index: 0,
            name,
            arguments: { n: 2 },
          });
          assert.equal(v.eval_count, 9);
          assert.equal(v.done, true);
        }
      };
      check(result);
      const response = await fetch(root + (google ? path + "streamGenerateContent" : "/api/chat"), {
        method: "POST",
        headers: { cookie, "content-type": "application/json" },
        body: JSON.stringify({ ...payload, stream: true }),
      });
      assert.equal(response.status, 200);
      check(JSON.parse((await response.text()).trim().replace(/^data: /, "")));
    }
    const hook = await request("/api/webhooks", {
      url: "http://127.0.0.1:" + mock.address().port + "/hook",
    });
    assert.equal((await request("/api/webhooks/" + hook.webhook.id + "/test", {})).delivered, true);
    await request("/api/webhooks/" + hook.webhook.id, undefined, true, "DELETE");
    const proxyPath = "/api/settings/proxies";
    const { DatabaseSync } = await import("node:sqlite");
    const db = new DatabaseSync(join(data, "storage.sqlite"));
    try {
      db.prepare("INSERT OR REPLACE INTO key_value VALUES('proxyConfig','providers',?)").run(
        JSON.stringify({
          legacy: {
            type: "http",
            host: "127.0.0.1",
            port: String(mock.address().port),
            password: "test-only",
          },
        })
      );
    } finally {
      db.close();
    }
    assert.equal((await request("/api/settings/proxy")).providers.legacy.password, "***");
    assert.equal((await request(proxyPath + "/migrate", {})).migrated, 1);
    assert.equal((await request(proxyPath + "/migrate", {})).skipped, true);
    const migrated = (await request(proxyPath)).items[0];
    assert.equal(migrated.password, "***");
    assert.equal(
      (await request("/api/settings/proxy/test", { proxyId: migrated.id })).success,
      false
    );
    const server = await request(proxyPath, {
      host: "127.0.0.1",
      port: mock.address().port,
      name: "Test",
      type: "http",
      username: "test",
      password: "secret",
    });
    assert.equal(server.password, "***");
    const assigned = { proxyId: server.id, scope: "account", scopeId: connections[0].id };
    await request(proxyPath + "/assignments", assigned, true, "PUT");
    const via = await request("/v1/chat/completions", body);
    assert.equal(via.path, "http://127.0.0.1:" + mock.address().port + "/v1/chat/completions");
    assert.equal((await request(proxyPath + "/health")).total, 1);
    await request(
      "/api/v1/management/proxies/assignments",
      { ...assigned, proxyId: null },
      true,
      "PUT"
    );
    await request(proxyPath + "?id=" + server.id, undefined, true, "DELETE");
    const { searchCatalog } = JSON.parse(
      await readFile(new URL("../schema/public-catalog.json", import.meta.url), "utf8")
    );
    assert.deepEqual(
      (await request("/v1/search")).data.map((p) => p.id),
      searchCatalog.filter((p) => p.kind === "search" && !p.disabled).map((p) => p.id)
    );
    for (const path of [
      "/api/usage/quota",
      "/api/usage/utilization?range=24h",
      "/api/usage/combo-health?range=24h",
      "/api/resilience",
      "/api/policies",
      "/api/evals",
      "/api/skills",
      "/api/skills/executions",
      "/api/compliance/audit-log",
      "/api/usage/analytics",
      "/api/monitoring/health",
      "/api/logs/export",
      "/api/version-manager/status",
      "/api/translator/history",
      "/api/openapi/spec",
      "/api/v1/search/analytics",
      "/api/health/degradation",
      "/api/usage/provider-limits",
      "/api/telemetry/summary",
      "/api/models/availability",
      "/api/combos/metrics",
    ]) {
      await request(path);
    }
    const result = await request("/api/evals", {
      suiteId: "golden-set",
      outputs: { "gs-01": "Hello" },
    });
    assert.equal(result.results[0].passed, true);
    const preview = await request("/api/openapi/try", { method: "GET", path: "/api/keys" });
    assert.equal(preview.status, 200);
    const pkce = await request("/api/oauth/claude/authorize");
    assert.equal(new URL(pkce.authUrl).searchParams.get("code_challenge"), pkce.codeChallenge);
    const rejected = await fetch(root + "/api/oauth/claude/exchange", {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify({ ...pkce, state: "wrong", code: "invalid" }),
    });
    assert.equal(rejected.status, 400);
    const skill = await request("/api/skills/install", {
      name: "sample",
      handlerCode: "return 1",
      schema: { input: {}, output: {} },
    });
    const skills = await request("/api/skills");
    assert.equal(skills.skills[0].id, skill.id);
    assert.deepEqual(skills.data, skills.skills);
    assert.equal((await request("/api/skills?mode=off")).total, 0);
    await request("/api/skills/" + skill.id, undefined, true, "DELETE");
    const beforeBackup = await request("/api/storage/health");
    const flagRoute = "/api/settings/feature-flags";
    const setMandatory = (value) =>
      request(flagRoute, { key: "REQUIRE_API_KEY", value }, true, "PUT");
    const mandatory = async () =>
      (await request(flagRoute)).flags.find((f) => f.key === "REQUIRE_API_KEY");
    await setMandatory("false");
    const backup = await request("/api/db-backups", {}, true, "PUT");
    await setMandatory("true");
    const storage = await request("/api/storage/health");
    assert.equal(storage.driver, "sqlite");
    assert.ok(storage.sizeBytes > 0);
    assert.equal(storage.backupCount, beforeBackup.backupCount + 1);
    assert.ok(Number.isFinite(Date.parse(storage.lastBackupAt)));
    assert.equal(storage.retentionDays.call, 7);
    assert.equal(backup.created, true);
    assert.equal((await request("/api/db-backups")).backups[0].id, backup.id);
    await request("/api/settings/system-prompt", { enabled: false }, true, "PUT");
    assert.equal((await request("/api/settings/system-prompt")).enabled, false);
    await request("/api/db-backups", { backupId: backup.id });
    // Restoring a trusted local snapshot restores its configuration.
    assert.equal((await mandatory()).effectiveValue, "false");
    assert.equal((await mandatory()).source, "db");
    assert.equal((await request("/api/settings/system-prompt")).enabled, true);
    const backupJson = await request("/api/settings/export-json");
    assert.equal(backupJson.settings.password, undefined);
    assert.ok(backupJson.providerConnections[0].apiKey.startsWith("enc:v1:"));
    assert.equal((await request("/api/settings/import-json", backupJson)).success, true);
    const archive = await fetch(root + "/api/db-backups/exportAll?format=zip", {
      headers: { cookie },
    });
    assert.equal(archive.headers.get("content-type"), "application/zip");
    assert.equal(
      Buffer.from(await archive.arrayBuffer())
        .subarray(0, 2)
        .toString(),
      "PK"
    );
    const file = await fetch(root + "/api/db-backups/export", { headers: { cookie } });
    const buffer = await file.arrayBuffer();
    await request("/api/settings/system-prompt", { enabled: false }, true, "PUT");
    // A database imported from outside must preserve local authentication.
    await setMandatory("true");
    const restored = await fetch(root + "/api/db-backups/import", {
      method: "POST",
      headers: { cookie, "content-type": "application/octet-stream" },
      body: buffer,
    });
    assert.equal(restored.status, 200);
    assert.equal((await mandatory()).effectiveValue, "true");
    assert.equal((await mandatory()).source, "db");
    await setMandatory(undefined);
    assert.equal((await mandatory()).source, "env");
    assert.equal((await request("/api/settings/system-prompt")).enabled, true);
    await request("/api/keys/" + key.id, undefined, true, "DELETE");
    assert.equal((await call("test/model")).status, 401);
  }
  const { id: memory } = await request("/api/memory", { key: "test", content: "hello" });
  assert.equal((await request("/api/memory/" + memory.id)).memory.content, "hello");
  assert.equal((await request("/api/memory?type=factual")).stats.total, 1);
  await request("/api/memory/" + memory.id, undefined, true, "DELETE");
  const { mapping } = await request("/api/model-combo-mappings", {
    pattern: "gpt-*",
    comboId: combo.id,
  });
  assert.equal(mapping.comboName, combo.name);
  await request("/api/combos/" + combo.id, { models: ["test/changed"] }, true, "PUT");
  const mapped = await request("/v1/chat/completions", {
    model: "GPT-TEST",
    messages: [{ role: "user", content: "hello" }],
  });
  assert.equal(mapped.model, "changed");
  const embedding = await request("/v1/embeddings", {
    model: "test/local-embedding",
    input: "text",
  });
  assert.equal(embedding.path, "/v1/embeddings");
  assert.equal(embedding.model, "local-embedding");
  if (native) {
    const alias = await request("/api/v1/multimodal-embeddings", {
      model: "test/local-embedding",
      input: "image caption",
    });
    assert.equal(alias.path, "/v1/embeddings");
    assert.equal(alias.model, embedding.model);
    await request("/api/provider-models", {
      provider: node.id,
      modelId: "local-embedding",
      supportedEndpoints: ["embeddings"],
    });
    async function catalog(path) {
      const start = Math.floor(Date.now() / 1000);
      const { data } = await request(path);
      const end = Math.floor(Date.now() / 1000);
      assert.ok(data.some((m) => m.id === node.id + "/local-embedding"));
      return data.map(({ created, ...model }) => {
        assert.ok(Number.isInteger(created) && created >= start && created <= end, path);
        return model;
      });
    }
    assert.deepEqual(
      await catalog("/api/v1/multimodal-embeddings"),
      await catalog("/api/v1/embeddings")
    );
  }
  if (native) {
    const path = "/api/providers/" + node.id + "/param-filters";
    const invoke = async () =>
      (
        await request("/v1/chat/completions", {
          model: "test/filtered",
          messages: [{ role: "user", content: "filter" }],
          temperature: 0.4,
          top_p: 0.9,
        })
      ).echo;
    await request(
      path,
      {
        block: ["temperature"],
        models: { filtered: { allow: ["temperature"], block: ["top_p"] } },
      },
      true,
      "PUT"
    );
    assert.deepEqual(await invoke(), { temperature: 0.4 });
    await request(path, undefined, true, "DELETE");
    assert.deepEqual(await invoke(), { temperature: 0.4, top_p: 0.9 });
  }
  await request("/api/combos/reorder", { comboIds: [combo.id] });
  await request("/api/model-combo-mappings/" + mapping.id, undefined, true, "DELETE");
  const { webhook } = await request("/api/webhooks", { url: "http://127.0.0.1:1234/hook" });
  assert.notEqual((await request("/api/webhooks")).webhooks[0].secret, webhook.secret);
  await request("/api/webhooks/" + webhook.id, undefined, true, "DELETE");
  await request("/api/combos/" + combo.id, undefined, true, "DELETE");
  const providerPath = "/api/providers/" + connections[0].id;
  await request(providerPath, { isActive: false }, true, "PUT");
  assert.equal((await request(providerPath)).connection.isActive, false);
  await request(providerPath, undefined, true, "DELETE");
  assert.equal((await request("/api/providers")).connections.length, 0);
  await request("/api/provider-nodes/" + node.id, undefined, true, "DELETE");
  if (native) {
    // The incoming suffix belongs only to native Responses providers.
    for (const apiType of ["chat", "responses"]) {
      const { node: routeNode } = await request("/api/provider-nodes", {
        name: "Route " + apiType,
        prefix: "route-" + apiType,
        apiType,
        baseUrl: "http://127.0.0.1:" + mock.address().port + "/v1",
      });
      const { connection } = await request("/api/providers", {
        provider: routeNode.id,
        name: "Fixture",
        apiKey: "upstream-test",
      });
      const input = [
        { type: "message", role: "user", content: [{ type: "input_text", text: "example" }] },
      ];
      const result = await request("/api/v1/responses/compact", {
        model: "route-" + apiType + "/response-route",
        input,
        stream: false,
        temperature: 0.7,
      });
      if (apiType === "chat") {
        assert.equal(result.object, "response");
        assert.equal(result.output_text, "compact reply");
        assert.equal(responseRouteRequest.path, "/v1/chat/completions");
        assert.equal(responseRouteRequest.input, undefined);
        assert.deepEqual(responseRouteRequest.messages.at(-1), {
          role: "user",
          content: [{ type: "text", text: "example" }],
        });
      } else {
        assert.equal(result.path, "/v1/responses/compact");
        assert.deepEqual(result.echoInput, input);
        assert.equal(result.echoMessages, undefined);
      }
      await request("/api/providers/" + connection.id, undefined, true, "DELETE");
      await request("/api/provider-nodes/" + routeNode.id, undefined, true, "DELETE");
    }
  }
  await request("/api/auth/logout", {});
  console.log("Dashboard integration passed");
} finally {
  child.kill("SIGTERM");
  await finished;
  mock.close();
  await rm(data, { recursive: true, force: true });
}
