import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { join } from "node:path";
import { symlink, writeFile, readFile } from "node:fs/promises";
import { createHash, randomBytes } from "node:crypto";
import { execFileSync } from "node:child_process";
export default async function stage({ home, bin, call, pair, nativeFetch, start, ref }) {
  const events = [];
  const server = createServer(async (req, res) => {
    const path = req.url;
    let raw = "";
    for await (const chunk of req) raw += chunk;
    const reply = (v, n = 200) => {
      res.writeHead(n, { "content-type": "application/json" });
      res.end(JSON.stringify(v));
    };
    events.push({ path, raw, method: req.method });
    if (path === "/v1/models") return reply({ data: [{ id: "demo" }] });
    if (
      path === "/v1/chat/completions" &&
      raw.includes("omni_validation_") &&
      JSON.parse(raw).model === "proof"
    ) {
      const request = JSON.parse(raw),
        nonce = request.messages[0].content.split(": ").at(-1);
      const message = {
        role: "assistant",
        content: request.messages.length === 1 ? nonce : request.messages.at(-2).content,
      };
      if (request.tools) {
        message.content = null;
        message.tool_calls = [
          {
            type: "function",
            id: "fixture-call",
            function: { name: "omniroute_validation_echo", arguments: JSON.stringify({ nonce }) },
          },
        ];
      }
      return reply({
        id: crypto.randomUUID(),
        model: "proof",
        choices: [{ index: 0, message, finish_reason: request.tools ? "tool_calls" : "stop" }],
      });
    }
    if (path === "/v1/chat/completions" && raw.includes("cloudcode-test")) {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.end(
        'data: {"choices":[{"index":0,"delta":{"content":"cloud-test-result"}}]}\n\ndata: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n'
      );
      return;
    }
    if (path === "/v1/chat/completions" && raw.includes("Answer A (full context)"))
      return reply({
        model: "demo",
        choices: [
          { message: { role: "assistant", content: "VERDICT: SAME" }, finish_reason: "stop" },
        ],
        usage: { prompt_tokens: 100, completion_tokens: 10 },
      });
    if (path === "/v1/chat/completions")
      return reply({
        id: "test",
        model: "demo",
        choices: [
          { index: 0, message: { role: "assistant", content: "yes" }, finish_reason: "stop" },
        ],
        usage: { prompt_tokens: 10, completion_tokens: 1 },
      });

    if (path === "/chatgpt.com/backend-api/wham/usage") {
      await new Promise((r) => setTimeout(r, 120));
      return reply({
        rate_limit: { primary_window: { used_percent: 10, limit_window_seconds: 18000 } },
      });
    }
    if (path === "/chatgpt.com/backend-api/codex/responses") {
      res.writeHead(200, { "content-type": "text/event-stream" });
      return res.end('data: {"type":"response.completed"}\n\n');
    }

    if (path === "/chatgpt.com/backend-api/wham/rate-limit-reset-credits")
      return reply({ credits: [{ credit_id: "a" }, { id: "b", status: "consumed" }] });
    if (path === "/chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume")
      return reply({ outcome: "reset" });
    if (path.startsWith("/api.z.ai/api/biz/customer-package-reset/"))
      return reply({
        success: true,
        code: 200,
        data: { weekResets: [], fiveHourResets: [{ recordId: 7 }] },
      });

    if (path === "/v1/audio/translations") return reply({ text: "translated" });
    if (path === "/v1/images/edits") return reply({ data: [{ b64_json: "stage-image" }] });
    if (path === "/api.firecrawl.dev/v2/scrape") return reply({ data: { markdown: "local page" } });
    if (path === "/api.tavily.com/extract")
      return reply({ results: [{ raw_content: "local page" }] });
    if (path === "/api.stability.ai/v2beta/stable-image/upscale/fast")
      return reply({
        image:
          "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jR9kAAAAASUVORK5CYII=",
      });

    if (path.startsWith("/api2.cursor.sh/auth/poll?")) {
      if (events.filter((e) => e.path === path).length === 1) return reply({}, 404);
      return reply({ accessToken: "sample-access", refreshToken: "sample-refresh" });
    }

    if (path.startsWith("/api.github.com/search/repositories?"))
      return reply({
        items: [{ full_name: "stage/demo", description: "code", stargazers_count: 5 }],
      });
    if (path === "/raw.githubusercontent.com/fixture/example/main/skills/demo/SKILL.md")
      return res.end("Demo document");

    if (path.startsWith("/q.us-east-1.amazonaws.com/ListAvailableModels"))
      return reply({ models: [{ modelId: "demo" }] });
    if (path === "/www.googleapis.com/oauth2/v2/userinfo")
      return reply({ email: "agy-test@example.org", verified_email: true, name: "Person" });
    if (path === "/www.kimi.ai/api/auth/token/refresh")
      return reply({
        access_token:
          "e30." +
          Buffer.from(JSON.stringify({ sub: "local-kimi", exp: 2147483647 })).toString(
            "base64url"
          ) +
          ".mock",
        refresh_token: "rotated",
      });
    if (path.endsWith("/user-auth-credential/whoami"))
      return reply({
        email: "test@example.org",
        chatgpt_account_id: "acc",
        chatgpt_user_id: "user",
        chatgpt_plan_type: "plus",
        chatgpt_account_is_fedramp: false,
      });

    if (path === "/v0/management/auth-files")
      return reply({
        files: [
          { auth_index: "first", provider: "demo", access_token: "never-show", status: "active" },
        ],
      });

    if (path === "/api2.cursor.sh/auth/exchange_user_api_key")
      return reply({ accessToken: "fixture-bearer" });
    if (path === "/api2.cursor.sh/aiserver.v1.Demo/Example")
      return reply({
        method: req.method,
        verified: req.headers.authorization === "Bearer fixture-bearer" && !req.headers.cookie,
      });

    reply({ error: "missing fixture" }, 404);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const port = String(server.address().port),
    url = "http://127.0.0.1:" + port;
  const vars = {
    QUOTA_WIDGET_EMBED_ORIGINS: "https://panel.example.org",
    CLIPROXYAPI_PORT: String(port),
    CLIPROXYAPI_MANAGEMENT_KEY: "local",
    CLIPROXYAPI_HOST: "127.0.0.1",
    API_KEY_SECRET: randomBytes(32).toString("hex"),
    OMNIROUTE_VIDEO_BROKER_TOKEN: randomBytes(32).toString("hex"),
    MEDIA_FIXTURE_PORT: port,
    OMNIROUTE_ISSUE_AGENT_ENABLED: "1",
  };
  try {
    // Local CLI doubles are the only commands available to the server.
    await writeFile(
      join(bin, "tailscale"),
      `#!/bin/sh
case "$*" in
"status --json") echo '{"BackendState":"Running","Self":{"DNSName":"stage.example.test."}}' ;;
"funnel status --json") if [ -f "$HOME/.fixture-running" ]; then echo '{"AllowFunnel":{"stage.example.test:443":true}}'; else echo '{}'; fi ;;
"funnel --bg "*) touch "$HOME/.fixture-running" ;;
"funnel "*" off") rm -f "$HOME/.fixture-running" ;;
*) exit 2;;
esac
`,
      { mode: 0o700 }
    );
    await writeFile(
      join(bin, "ngrok"),
      `#!/bin/sh
echo '{"url":"https://fixture.invalid"}'
exec sleep 20
`,
      { mode: 0o700 }
    );
    const ff = process.env.STAGE_FFMPEG_BIN;
    let video;
    if (ff) {
      for (const exe of ["ffprobe", "ffmpeg"]) await symlink(join(ff, exe), join(bin, exe));
      const path = join(home, "video.mp4");
      execFileSync(join(bin, "ffmpeg"), [
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=blue:s=64x48:r=8",
        "-t",
        "1",
        "-c:v",
        "mpeg4",
        "-movflags",
        "+faststart",
        path,
      ]);
      video = await readFile(path);
    } else {
      video = Buffer.from("fixture-video");
      await writeFile(
        join(bin, "ffmpeg"),
        `#!/bin/sh
cat >/dev/null
printf '\\377\\330\\377\\331'
`,
        { mode: 0o700 }
      );
      await writeFile(
        join(bin, "ffprobe"),
        `#!/bin/sh
cat >/dev/null
echo '{"format":{"duration":"1"},"streams":[{"codec_type":"video","height":48,"width":64}]}'
`,
        { mode: 0o700 }
      );
    }
    // setup
    const { db, cookie, origin } = await start(vars);
    const get = async (path, method = "GET", status = 200, v, h) => {
      const r = await call(path, method, v, h);
      const raw = await r.text();
      assert.equal(r.status, status, method + " " + path + " " + raw.slice(0, 240));
      return raw ? JSON.parse(raw) : null;
    };
    const post = (p, v = {}, n = 200, h) => get(p, "POST", n, v, h);
    const errors = [];
    async function compare(...args) {
      try {
        return await pair(...args);
      } catch (e) {
        errors.push(e.message.slice(0, 330));
        console.error("Pair failed", args[0], e.message.slice(0, 330));
      }
    }
    await compare("settings/codex-wakeups", "GET", 200);
    await compare("tools/traffic-inspector/sessions", "GET", 200);
    for (const [method, suffix] of [
      ["GET", ""],
      ["DELETE", ""],
      ["POST", "/requests"],
      ["GET", "/export.har"],
    ])
      await compare(
        "tools/traffic-inspector/sessions/[id]" + suffix,
        method,
        404,
        method === "POST" ? {} : undefined,
        { id: "missing" }
      );
    await compare("oauth/trae/import", "GET", 200);

    await compare("providers/[id]/refresh-token", "POST", 404, {}, { id: "gone" });
    await compare("oauth/codex/import", "POST", 400, {});
    await compare("oauth/codex/import", "POST", 200, { accounts: [{}] });
    await compare("oauth/[provider]/import-export", "POST", 400, {}, { provider: "wrong" });
    await compare("oauth/codex/import-token", "POST", 400, { accessToken: "not-a-token" });

    await compare("v1/me/quota/[provider]", "GET", 404, undefined, { provider: "codex" });

    for (const content of ["help", "architecture", "routing", "debug", "unknown", "List providers"])
      await compare("copilot/chat", "POST", 200, { messages: [{ role: "user", content }] });
    await compare("tools/traffic-inspector/requests", "GET", 200);
    await compare("tools/traffic-inspector/requests/[id]", "GET", 404, undefined, {
      id: "unknown",
    });
    await compare(
      "tools/traffic-inspector/requests/[id]/annotation",
      "PUT",
      404,
      { annotation: "a" },
      { id: "unknown" }
    );

    await compare("providers/[id]/chatgpt-web-codex-doctor", "GET", 404, undefined, {
      id: "missing",
    });

    process.env.OMNIROUTE_ISSUE_AGENT_ENABLED = vars.OMNIROUTE_ISSUE_AGENT_ENABLED;
    await compare("token-health", "POST", 200, {});
    await compare("tools/traffic-inspector/requests", "DELETE", 204);
    await compare("v1/me/quota/[provider]", "PATCH", 404, {}, { provider: "codex" });
    await compare("oauth/codex/import", "POST", 200, {
      accounts: [{ access_token: "fixture", refresh_token: "fixture" }],
    });
    await compare(
      "oauth/[provider]/import-export",
      "POST",
      400,
      { accounts: [] },
      { provider: "agy" }
    );
    await compare("v0/management/auth-files", "GET", 200);
    await compare("v0/management/reset-quota", "POST", 404, { auth_index: "none" });
    await compare("v0/management/api-call", "POST", 404, {
      auth_index: "none",
      method: "GET",
      url: "https://chatgpt.com/backend-api/wham/usage",
    });
    await compare("oauth/cursor/login/cancel", "POST", 200, { sessionId: crypto.randomUUID() });
    await compare("oauth/cursor/login/poll", "POST", 410, { sessionId: crypto.randomUUID() });
    await compare("v1/images/upscale", "GET", 200);
    await compare("copilot/chat", "POST", 200, {
      messages: [{ role: "assistant", content: "hello" }],
    });
    await compare("copilot/chat", "POST", 200, {
      messages: [{ role: "user", content: "List my combos" }],
    });
    await compare("copilot/chat", "POST", 200, {
      messages: [{ role: "user", content: "List the API keys" }],
    });
    await compare("issue-agent/runs", "GET", 200);
    await compare("settings/transfer/export", "POST", 400, "{");
    await compare("settings/transfer/preview", "POST", 400, "{");
    await compare("settings/transfer/import", "POST", 400, "{");
    await compare("providers/command-code/auth/status", "GET", 400);
    await compare("providers/command-code/auth/apply", "POST", 400, {});
    await compare("providers/command-code/auth/status", "POST", 400, {});
    await compare("playground/simulate-route", "POST", 400, {});
    await compare("oauth/kiro/api-key", "POST", 400, "{");
    await compare("compression/compare/verify", "POST", 400, {
      provider: "stage-none",
      judgeModel: "demo",
      items: [{ id: "j", original: "abc", compressed: "bc" }],
    });

    const ss = "tools/traffic-inspector/sessions";
    // This is a hand-written offline record. No traffic capture or external requests.
    const { globalTrafficBuffer } = await import("../../src/mitm/inspector/buffer.ts");
    const sessionId = crypto.randomUUID(),
      sharedId = { id: sessionId };
    for (const store of [db, ref]) {
      store
        .prepare("INSERT INTO inspector_sessions(id,name,started_at) VALUES(?,?,?)")
        .run(sessionId, "paired", "2026-01-01T00:00:00.000Z");
    }
    await compare(ss + "/[id]", "PATCH", 200, { action: "rename", name: "updated" }, sharedId);
    const offline = {
      id: crypto.randomUUID(),
      sessionId,
      method: "GET",
      status: 200,
      host: "fixture.invalid",
      path: "/fixture",
      timestamp: "2026-01-01T00:00:01.000Z",
      source: "custom-host",
      detectedKind: "other",
      agent: "example",
      requestHeaders: {},
      responseHeaders: {},
      requestBody: null,
      responseBody: null,
      requestSize: 0,
      responseSize: 256,
      totalLatencyMs: 18,
      upstreamLatencyMs: 12,
    };
    await compare(
      ss + "/[id]/requests",
      "POST",
      201,
      { payload: JSON.stringify(offline) },
      sharedId
    );
    await compare(ss + "/[id]", "GET", 200, undefined, sharedId);
    globalTrafficBuffer.push({ ...offline });
    const savedRequest = "tools/traffic-inspector/requests/[id]";
    await pair(savedRequest, "GET", 200, undefined, { id: offline.id });
    await pair(
      savedRequest + "/annotation",
      "PUT",
      200,
      { annotation: "example" },
      { id: offline.id }
    );
    await pair(savedRequest, "GET", 200, undefined, { id: offline.id });
    for (const [route, params] of [
      [ss + "/[id]/export.har", sharedId],
      ["tools/traffic-inspector/export.har", {}],
    ]) {
      const result = await pair(route, "GET", 200, undefined, params);
      assert.equal(result.log.entries.length, 1);
      assert.equal(result.log.entries[0]._omniRouteId, offline.id);
    }
    await compare(ss + "/[id]", "DELETE", 204, undefined, sharedId);
    await compare("tools/traffic-inspector/requests", "DELETE", 204);
    const s = await pair(ss, "POST", 201, { name: "saved" });
    const item = ss + "/" + s.id;
    assert.equal(
      (
        await post(
          item + "/requests",
          {
            payload: JSON.stringify({
              host: "example.org",
              path: "/x?key=secret",
              requestHeaders: { authorization: "secret" },
            }),
          },
          201
        )
      ).seq,
      1
    );
    assert.equal((await get(item)).session.request_count, 1);
    assert.equal((await get(item, "PATCH", 200, { action: "rename", name: "new" })).name, "new");
    assert.ok((await get(item, "PATCH", 200, { action: "stop" })).ended_at);
    assert.ok(!JSON.stringify(await get(item + "/export.har")).includes("secret"));
    const diagnostic = "tools/traffic-inspector/requests";
    const view = await get(diagnostic + "?sessionId=" + s.id);
    assert.equal(view.total, 1);
    assert.ok(!JSON.stringify(view).includes("secret"));
    const entryUrl = diagnostic + "/" + view.requests[0].id;
    assert.equal((await get(entryUrl)).path, "/x");
    assert.equal(
      (await get(entryUrl + "/annotation", "PUT", 200, { annotation: "note" })).annotation,
      "note"
    );
    assert.equal((await get("tools/traffic-inspector/export.har")).log.entries.length, 1);
    await get(diagnostic, "DELETE", 204);
    assert.equal((await get(diagnostic)).total, 0);
    assert.equal((await get(item)).session.request_count, 1);
    await get(item, "DELETE", 204);
    db.exec(
      "INSERT INTO provider_connections(id,provider,auth_type,created_at,updated_at) VALUES('cx','codex','oauth',datetime('now'),datetime('now'))"
    );
    const wake = "settings/codex-wakeups",
      task = {
        name: "demo",
        enabled: true,
        connectionIds: ["cx"],
        schedule: { kind: "interval", minutes: 30 },
      };
    const created = (await post(wake, { action: "create", task }, 201)).task;
    assert.ok(created.nextRunAt);
    assert.equal(
      (await post(wake, { action: "update", id: created.id, task: { ...task, enabled: false } }))
        .task.nextRunAt,
      null
    );
    await compare("providers/[id]/ping", "POST", 404, {}, { id: "missing" });
    assert.equal((await post("token-health")).skipped, 1);
    assert.equal((await post("providers/cx/ping")).reason, "no_token");
    db.prepare("UPDATE provider_connections SET access_token=? WHERE id='cx'").run(
      "stage-local-only"
    );
    const run = (await post(wake, { action: "run", id: created.id }, 202)).run;
    assert.equal(run.trigger, "manual");
    await post(wake, { action: "run", id: created.id }, 409);
    let latest;
    for (let i = 0; i < 100; i++) {
      latest = (await get(wake)).runs[0];
      if (latest.status !== "running") break;
      await new Promise((r) => setTimeout(r, 20));
    }
    assert.equal(latest.results[0].reason, "completed");
    assert.equal(latest.status, "succeeded");
    assert.equal(latest.trigger, "manual");
    assert.equal(events.filter((e) => e.path.endsWith("/codex/responses")).length, 1);
    await post(wake, { action: "delete", id: created.id });
    const sample = "example-only-value",
      { zipSync, strToU8 } = await import("fflate");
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
      agy: { token: { access_token: sample, refresh_token: sample } },
    })) {
      const base = "providers/" + p + "-auth/";
      await compare(base + "import", "POST", 400, { source: { kind: "json", json: {} } });
      const payload = {
        source: { kind: "text", text: JSON.stringify(doc) },
        name: p,
        email: p + "@example.org",
      };
      const first = await post(base + "import", payload);
      assert.equal(first.created, true);
      assert.ok(!JSON.stringify(first).includes(sample));
      await post(base + "import", payload, 409);
      const reply = await post(base + "import-bulk", {
        entries: [
          { ...payload, json: doc },
          { name: "bad", json: {} },
        ],
        overwriteExisting: true,
      });
      assert.equal(reply.failed, 1);
      assert.equal(reply.created[0].id, first.connection.id);
      assert.ok(!JSON.stringify(reply).includes(sample));
      const archive = async (files) =>
        nativeFetch(origin + "/api/" + base + "zip-extract", {
          method: "POST",
          headers: { cookie },
          body: zipSync(files),
        });
      await compare(
        base + "zip-extract",
        "POST",
        200,
        zipSync({ "sample.json": strToU8('{"ok":true}') }),
        {},
        { "content-type": "application/zip" }
      );
      const result = await archive({
        "folder/demo.json": strToU8('{"ok":true}'),
        "bad.json": strToU8("no"),
        "other.md": strToU8("-"),
      });
      assert.equal(result.status, 200);
      const { entries } = await result.json();
      assert.equal(entries.find((x) => x.name === "demo.json").json.ok, true);
      assert.equal(entries.find((x) => x.name === "bad.json").parseError, "Not valid JSON");
      assert.equal((await archive({ "../escape.json": strToU8("{}") })).status, 400);
      assert.equal((await archive({ "too.json": new Uint8Array(262145) })).status, 400);
    }
    const credential = { name: "stage", apiKey: sample, provider: "openai" };
    const multi = await post("providers/bulk", {
      provider: "openai",
      entries: [credential, credential],
    });
    assert.equal(multi.success, 2);
    assert.notEqual(multi.created[1].name, multi.created[0].name);
    assert.equal((await post("providers/import", { entries: [credential] })).success, 1);
    assert.ok(
      (await post("providers/zed/manual-import", { provider: "openai", token: sample }))
        .connectionId
    );
    assert.ok(
      (await post("oauth/trae/import", { accessToken: sample, userRegion: "SG" })).connection.id
    );
    const state = (await post("oauth/trae/authorize-state")).state;
    const authorize = async (host) => {
      const u = new URL("/authorize", origin);
      u.search = new URLSearchParams({
        host,
        loginTraceID: state,
        userJwt: JSON.stringify({ Token: sample }),
      });
      const r = await nativeFetch(u);
      assert.equal(r.status, 200);
      const s = await r.text();
      assert.ok(!s.includes(sample));
      return s;
    };
    assert.match(await authorize("https://bad.example"), /Unexpected Trae/);
    assert.match(await authorize("https://api-us-east.trae.ai"), /"success":true/);
    assert.match(await authorize("https://api-us-east.trae.ai"), /expired login/);
    const imported = {
      id: crypto.randomUUID(),
      key: "sk-" + crypto.randomUUID(),
      name: "stage",
      noLog: true,
      allowedModels: ["demo"],
      dailyUsageLimitUsd: 3,
    };
    const saved = await post("keys/import", imported, 201);
    assert.equal(saved.id, imported.id);
    assert.ok(!JSON.stringify(saved).includes(imported.key));
    assert.equal((await post("keys/import", { ...imported, name: "ignored" })).name, "stage");
    await post("keys/import", { ...imported, id: crypto.randomUUID() }, 409);
    await post("keys/import", { ...imported, key: "invalid" }, 400);
    await post(
      "keys/import",
      {
        ...imported,
        id: crypto.randomUUID(),
        key: "sk-" + crypto.randomUUID(),
        scopes: ["lease:exclusive"],
      },
      400
    );
    assert.equal(
      db
        .prepare("SELECT count(*) AS n FROM api_keys WHERE id=? AND key<>?")
        .get(imported.id, imported.key).n,
      1
    );
    const mgr = "v0/management/";
    const files = await get(mgr + "auth-files");
    assert.equal(
      files.files.find((f) => f.provider === "codex" && f.id !== "cx").id_token.chatgpt_account_id,
      "stage"
    );
    assert.ok(!JSON.stringify(files).includes(sample));
    db.exec("UPDATE provider_connections SET rate_limited_until='2099-01-01' WHERE id='cx'");
    assert.equal((await post(mgr + "reset-quota", { auth_index: "cx" })).cleared, 1);
    const apiCall = {
      auth_index: "cx",
      method: "GET",
      url: "https://chatgpt.com/backend-api/wham/usage",
    };
    assert.equal(
      JSON.parse((await post(mgr + "api-call", apiCall)).body).rate_limit.primary_window
        .used_percent,
      10
    );
    await post(mgr + "api-call", { ...apiCall, url: "https://example.org/" }, 403);
    const glm = (await post("providers/zed/manual-import", { provider: "glm", token: sample }))
      .connectionId;
    for (const [p, connectionId] of [
      ["codex-reset-credit", "cx"],
      ["glm-reset-card", glm],
    ]) {
      const path = "usage/" + p;
      await compare(path, "GET", 400);
      await compare(path, "POST", 400, {});
      const cards = await get(path + "?connectionId=" + connectionId);
      assert.equal(cards.availableCount, 1);
      const input = {
        connectionId,
        creditId: cards.credits[0].selectionToken,
        idempotencyKey: crypto.randomUUID(),
      };
      assert.equal((await post(path, input)).outcome, "reset");
      assert.equal((await post(path, input)).outcome, "reset");
      assert.equal(events.filter((e) => e.raw.includes(input.idempotencyKey)).length, 1);
    }
    const { node } = await post(
      "provider-nodes",
      { name: "Stage local", prefix: "stageprovider", apiType: "chat", baseUrl: url + "/v1" },
      201
    );
    const { connection } = await post(
      "providers",
      { provider: node.id, name: "stage-provider", apiKey: sample },
      201
    );
    const demo = "stageprovider/demo";
    for (const [path, field] of [
      ["audio/translations", "file"],
      ["images/edits", "image"],
    ]) {
      const form = new FormData();
      form.append("model", demo);
      form.append(
        field,
        new Blob(["preserved-bytes"], { type: field === "file" ? "audio/wav" : "image/png" }),
        "test.bin"
      );
      form.append("prompt", "translate");
      const res = await nativeFetch(origin + "/api/v1/" + path, {
        method: "POST",
        headers: { cookie },
        body: form,
      });
      const out = await res.text();
      assert.equal(res.status, 200, path + " " + out.slice(0, 160));
      const event = events.find((e) => e.path === "/v1/" + path);
      assert.ok(event.raw.includes("preserved-bytes"));
      assert.ok(event.raw.includes("demo"));
      assert.ok(!event.raw.includes("stageprovider/"));
    }
    for (const provider of ["firecrawl", "stability-ai", "tavily-search"])
      await post("providers/zed/manual-import", { provider, token: sample });
    for (const provider of ["firecrawl", "tavily-search"]) {
      const page = await post("v1/web/fetch", { provider, url: "https://example.org" });
      assert.equal(page.content, "local page");
    }
    await post("v1/web/fetch", { url: "http://127.0.0.1/" }, 400);
    assert.equal(
      (
        await post("v1/images/upscale", {
          image: "iVBORw0KGgo=",
          model: "stability-ai/fast",
          response_format: "b64_json",
        })
      ).data[0].b64_json,
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jR9kAAAAASUVORK5CYII="
    );
    await compare("playground/simulate-route", "POST", 200, {
      combo: {
        strategy: "priority",
        name: "test",
        targets: [
          { provider: "unconfigured-stage", model: "haiku-200k" },
          { provider: "unknown-stage", model: "gemini-1m" },
        ],
      },
    });
    await compare("playground/simulate-route", "POST", 404, { comboId: "missing" });
    await compare("issue-agent/runs", "POST", 400, { mode: "live" });
    assert.equal((await get("issue-agent/runs")).enabled, true);
    const triage = {
      mode: "recorded-triage",
      issueUrl: "https://github.com/example/test/issues/12",
      recordedContext: {
        title: "fix a bug",
        comments: [{ body: "api_key=do-not-persist", isBot: true }],
      },
    };
    const dry = await post("issue-agent/runs", triage);
    assert.equal(dry.context.intent, "bugfix");
    assert.ok(!(await readFile(dry.auditPath, "utf8")).includes("do-not-persist"));
    assert.equal(
      (await post("issue-agent/runs", { ...triage, dryRun: false, model: demo })).completion
        .choices[0].message.content,
      "yes"
    );
    const check = "provider-models/validate-and-add",
      proof = {
        provider: node.id,
        connectionId: connection.id,
        modelId: "proof",
        allowInference: true,
      };
    await post(check, { ...proof, allowInference: false }, 400);
    await post(check, { ...proof, modelId: "invalid" }, 422);
    assert.equal((await post(check, proof, 201)).persistenceVerified, true);
    await post(check, proof, 409);
    const custom = JSON.parse(
      db
        .prepare("SELECT value FROM key_value WHERE namespace='customModels' AND key=?")
        .get(node.id).value
    );
    assert.equal(custom.length, 1);
    assert.equal(custom[0].validation.stages.toolCall, "passed");
    const ts = "tunnels/tailscale";
    assert.equal((await get(ts + "/check")).binaryPath, join(bin, "tailscale"));
    assert.equal((await get(ts)).phase, "stopped");
    assert.equal((await post(ts + "/start-daemon")).status.loggedIn, true);
    assert.equal((await post(ts + "/login")).alreadyLoggedIn, true);
    const install = await call(ts + "/install", "POST", {});
    assert.equal(install.status, 200);
    assert.match(await install.text(), /event: done/);
    assert.equal((await post(ts + "/enable")).apiUrl, "https://stage.example.test/v1");
    assert.equal((await get(ts)).enabled, true);
    assert.equal((await post(ts + "/disable")).status.running, false);
    const ng = "tunnels/ngrok";
    assert.equal((await get(ng)).running, false);
    assert.equal(
      (await post(ng, { action: "enable", authToken: "fixture" })).status.apiUrl,
      "https://fixture.invalid/v1"
    );
    assert.equal((await post(ng, { action: "disable" })).status.running, false);
    await post(ts + "/enable", {}, 403, { cookie, "x-forwarded-for": "127.0.0.1" });
    const cc = "providers/command-code/auth/";
    const auth = await post(cc + "start"),
      ccState = { state: auth.state };
    assert.equal((await get(cc + "status?state=" + auth.state)).status, "pending");
    const callback = { ...ccState, apiKey: sample, keyName: "Command case" };
    await post(cc + "callback", callback, 403, { origin: "https://untrusted.example" });
    const received = await post(cc + "callback", callback, 200, {
      origin: "https://commandcode.ai",
    });
    assert.equal(received.status, "received");
    assert.ok(!JSON.stringify(received).includes(sample));
    await post(cc + "callback", callback, 400, { origin: "https://commandcode.ai" });
    assert.equal((await post(cc + "status", ccState)).status, "received");
    assert.equal((await post(cc + "apply", ccState)).connection.name, "Command case");
    await post(cc + "apply", ccState, 409);
    assert.equal((await post(cc + "status", ccState)).status, "applied");
    assert.equal(
      db.prepare("SELECT encrypted_api_key FROM command_code_auth_sessions").get()
        .encrypted_api_key,
      null
    );
    const cursor = "oauth/cursor/login/";
    const begin = await post(cursor + "start");
    assert.ok(new URL(begin.loginUrl).searchParams.get("challenge"));
    assert.ok(!begin.loginUrl.includes("verifier"));
    const poll = { sessionId: begin.sessionId };
    assert.equal((await post(cursor + "poll", poll)).status, "pending");
    assert.equal((await post(cursor + "poll", poll)).connection.provider, "cursor");
    await post(cursor + "poll", poll, 410);
    const other = (await post(cursor + "start")).sessionId;
    assert.equal((await post(cursor + "cancel", { sessionId: other })).cancelled, true);
    await post(cursor + "poll", { sessionId: other }, 410);
    const broker = {
      cookie,
      "x-omniroute-video-bridge-broker": vars.OMNIROUTE_VIDEO_BROKER_TOKEN,
      "x-omniroute-video-bridge-principal": imported.id,
    };
    const vd = "modality-bridge/video/drilldown";
    const { compareVideoStore } = await import("./rust-video-store.mjs");
    await compareVideoStore({ call, broker, origin });
    await get(vd, "GET", 403);
    const extraction = await nativeFetch(origin + "/api/modality-bridge/video/extract?frames=1", {
      method: "POST",
      headers: { ...broker, "content-type": "application/octet-stream" },
      body: video,
    });
    assert.equal(
      extraction.status,
      200,
      await extraction
        .clone()
        .text()
        .then((s) => s.slice(0, 150))
    );
    const { frames, durationSeconds } = await extraction.json();
    assert.equal(frames.length, 1);
    assert.match(frames[0].dataUri, /^data:image\/jpeg;base64,/);
    const stored = await call(
      vd,
      "POST",
      {
        derivation: {
          policy: "uniform",
          version: "1",
          parentContentHash: "sha256:" + createHash("sha256").update(video).digest("hex"),
        },
        durationSeconds,
        frames,
        videoRef: "vid1",
        sessionId: "session1",
      },
      broker
    );
    assert.equal(stored.status, 201);
    const handle = stored.headers.get("x-omniroute-video-drilldown");
    const itemUrl = vd + "?videoRef=vid1&sessionId=session1";
    assert.equal((await get(itemUrl, "GET", 200, undefined, broker)).frames[0].height, 48);
    await get(itemUrl, "GET", 404, undefined, {
      ...broker,
      "x-omniroute-video-bridge-principal": "other",
    });
    const remote = "v1/video-bridge/drilldown?handle=" + handle,
      apiHeaders = { authorization: "Bearer " + imported.key };
    await get(remote, "GET", 403, undefined, apiHeaders);
    for (const k of ["videoBridgeDrilldownEnabled", "videoBridgeDrilldownRemoteEnabled"])
      db.prepare(
        "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('settings',?,'true')"
      ).run(k);
    assert.equal((await get(remote, "GET", 200, undefined, apiHeaders)).frames.length, 1);
    assert.equal((await get(remote, "DELETE", 200, undefined, apiHeaders)).removed, 1);
    assert.equal(
      (await get(vd + "?sessionId=session1", "DELETE", 200, undefined, broker)).removed,
      0
    );
    await get(remote, "GET", 404, undefined, apiHeaders);
    await compare("github-skills", "POST", 200, {
      repoName: "example/demo",
      targets: ["claude", "hermes"],
    });
    await compare("skills/collect/install", "POST", 200, {
      repoName: "demo/office",
      targets: ["codex", "claude"],
      description: "report",
    });
    assert.equal((await get("github-skills?query=stage")).total, 1);
    assert.equal((await get("skills/collect/detect")).totalSkills, 1);
    const installSkill = await post("skills/skillssh/install", {
      name: "Stage",
      source: "fixture/example",
      skillId: "demo",
      description: "demo",
      version: "1.0.0",
    });
    assert.equal(
      db
        .prepare("SELECT handler FROM skills WHERE id=?")
        .get(installSkill.id)
        .handler.endsWith("Demo document"),
      true
    );
    const chaos = { task: "Reply yes", providers: [connection.id] };
    await post("chaos/run", chaos, 400);
    await get("chaos/config", "PUT", 200, {
      enabled: true,
      providerOverrides: [{ enabled: true, providerId: connection.id, modelId: demo }],
    });
    assert.equal((await post("chaos/run", chaos)).models[0].content, "yes");
    const chaosKey = await post("keys", { name: "chaos", chaosModeEnabled: true }, 201);
    const chaosResult = await post(
      "skills/collect/chaos",
      { ...chaos, mode: "collaborative" },
      200,
      { authorization: "Bearer " + chaosKey.key }
    );
    assert.equal(chaosResult.summary, "yes");
    await post("skills/collect/chaos", chaos, 403, apiHeaders);

    const makeJwt = (data) =>
      "eyJhbGciOiJub25lIn0." + Buffer.from(JSON.stringify(data)).toString("base64url") + ".mock";
    const personal = await post("oauth/codex/import-token", {
      accessToken: "at-local-personal",
      name: "trial",
    });
    assert.equal(personal.connection.email, "test@example.org");
    const personalRow = db
      .prepare(
        "SELECT access_token,auth_type,provider_specific_data FROM provider_connections WHERE id=?"
      )
      .get(personal.connection.id);
    assert.equal(personalRow.auth_type, "access_token");
    assert.equal(
      JSON.parse(personalRow.provider_specific_data).authMethod,
      "personal_access_token"
    );
    assert.notEqual(personalRow.access_token, "at-local-personal");
    const accountImport = {
      accessToken: makeJwt({ exp: 2147483647 }),
      refreshToken: "local-refresh",
      account_id: "stage-acc",
      email: "tester@example.org",
    };
    const importBatch = await post("oauth/codex/import", {
      accounts: [{}, accountImport, accountImport],
    });
    assert.equal(importBatch.imported, 2);
    assert.equal(importBatch.failed, 1);
    assert.equal(importBatch.results[1].connectionId, importBatch.results[2].connectionId);
    assert.equal(importBatch.results[2].unchanged, true);
    const manualKey = await post("oauth/kiro/api-key", { apiKey: "local-kiro-demo" });
    assert.equal(
      (await post("oauth/kiro/api-key", { apiKey: "local-kiro-demo" })).connection.id,
      manualKey.connection.id
    );
    const googleTokens = {
      access_token: "local-google",
      refresh_token: "test-refresh",
      expires_in: 300,
    };
    const blob =
      "omniroute-cred-v1." +
      Buffer.from(JSON.stringify({ v: 1, provider: "agy", tokens: googleTokens })).toString(
        "base64url"
      );
    const google = await post("oauth/agy/paste-credentials", { blob });
    assert.equal(google.connection.email, "agy-test@example.org");
    await post("oauth/antigravity/paste-credentials", { blob }, 400);
    const importedGoogle = await post("oauth/agy/import-export", {
      accounts: [{ token: googleTokens }, { email: "other@example.org", token: googleTokens }],
    });
    assert.equal(importedGoogle.failed, 1);
    assert.equal(importedGoogle.results[0].connectionId, google.connection.id);
    db.prepare(
      "INSERT INTO provider_connections(id,provider,auth_type,refresh_token,created_at,updated_at) VALUES('km','kimi-web','apikey','mock',datetime('now'),datetime('now'))"
    ).run();
    assert.equal((await post("providers/km/refresh-token")).user.userId, "local-kimi");
    assert.notEqual(
      db.prepare("SELECT refresh_token FROM provider_connections WHERE id='km'").get()
        .refresh_token,
      "mock"
    );

    const quotaPath = "v1/me/quota/codex";
    db.exec("INSERT OR REPLACE INTO key_value VALUES('feature_flags','QUOTA_SELF_PANEL','true')");
    db.exec(
      "INSERT INTO quota_pools(id,connection_id,name,borrow_mode) VALUES('pool-hidden','cx','Shared','consent')"
    );
    db.prepare(
      "INSERT INTO quota_allocations(pool_id,api_key_id,weight) VALUES ('pool-hidden',?,75)"
    ).run(imported.id);
    db.exec(
      'INSERT INTO provider_plans(connection_id,provider,dimensions_json) VALUES (\'cx\',\'codex\',\'[{"unit":"requests","window":"daily","limit":100}]\')'
    );
    const myQuota = await get(quotaPath, "GET", 200, undefined, apiHeaders);
    const poolRef = myQuota.pools[0].ref;
    assert.match(poolRef, /^qpr_[0-9a-f]{32}$/);
    assert.equal(myQuota.pools[0].dimensions[0].yourShare.fairShare, 75);
    assert.ok(!JSON.stringify(myQuota).includes("pool-hidden"));
    const patchQuota = (v, n = 200, h = apiHeaders) =>
      get(quotaPath, "PATCH", n, { pool: poolRef, lendingPercent: 15, ...v }, h);
    await patchQuota({ lendingUntil: 1 }, 400);
    assert.equal(
      (await patchQuota({ lendingUntil: Date.now() + 60000 })).pools[0].lendingActive,
      true
    );
    const secondary = {
      id: crypto.randomUUID(),
      key: "sk-" + crypto.randomUUID(),
      name: "secondary",
    };
    await post("keys/import", secondary, 201);
    db.prepare(
      "INSERT INTO quota_allocations(pool_id,api_key_id,weight) VALUES ('pool-hidden',?,25)"
    ).run(secondary.id);
    await patchQuota({}, 404, { authorization: "Bearer " + secondary.key });
    db.prepare("UPDATE quota_allocations SET lending_percent=40 WHERE api_key_id=?").run(
      secondary.id
    );
    db.prepare(
      "INSERT INTO quota_allocation_model_caps VALUES ('pool-hidden',?,'private-model',20,'requests')"
    ).run(imported.id);
    db.exec(
      "INSERT INTO quota_schedules(id,pool_id,label,days,start_minute,end_minute,mode,budget_unit,budget_value) VALUES('weekday','pool-hidden','Daily','0,1,2,3,4,5,6',0,1440,'allow','requests',50)"
    );
    const limited = await get(quotaPath, "GET", 200, undefined, apiHeaders);
    assert.equal(limited.pools[0].dimensions[0].yourShare.borrowAvailable, 10);
    assert.deepEqual(limited.blocks.modelCaps, [
      {
        pool: poolRef,
        model: "private-model",
        unit: "requests",
        window: "hourly",
        cap: 20,
        consumed: 0,
        reached: false,
      },
    ]);
    assert.equal(limited.blocks.schedules[0].state, "open");
    assert.equal(limited.blocks.schedules[0].budget.exhausted, false);
    assert.ok(!JSON.stringify(limited).includes(secondary.id));
    db.exec("UPDATE quota_schedules SET mode='block' WHERE id='weekday'");
    assert.equal(
      (await get(quotaPath, "GET", 200, undefined, apiHeaders)).blocks.schedules[0].reason,
      "blackout"
    );
    db.exec("DELETE FROM quota_schedules WHERE id='weekday'");
    assert.equal((await patchQuota({ lendingPercent: 0 })).pools[0].lendingUntil, null);
    await get("usage/om-usage?format=json", "GET", 403, undefined, apiHeaders);
    db.prepare("UPDATE api_keys SET allow_usage_command=1 WHERE id=?").run(imported.id);
    assert.equal(
      (await get("usage/om-usage?format=json", "GET", 200, undefined, apiHeaders)).allowed,
      true
    );
    assert.match(
      await (await call("usage/om-usage", "GET", undefined, apiHeaders)).text(),
      /Personal quota/
    );

    const resultClip = await get("services/cliproxy/accounts");
    assert.equal(resultClip.state, "ready");
    assert.equal(resultClip.accounts[0].authIndex, "first");
    assert.ok(!JSON.stringify(resultClip).includes("never-show"));
    assert.equal(
      (await post("copilot/chat", { messages: [{ role: "user", content: "List providers" }] }))
        .toolCalls[0].name,
      "listProviders"
    );
    db.prepare("INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES ('pricing',?,?)").run(
      node.id,
      JSON.stringify({ demo: { input: 1, output: 2 } })
    );
    const judged = await post("compression/compare/verify", {
      provider: node.id,
      judgeModel: "demo",
      costCapUsd: 0.00001,
      items: ["a", "b"].map((id) => ({ id, original: "A", compressed: "A" })),
    });
    assert.equal(judged.results[0].verdict, "same");
    assert.equal(judged.capped, true);
    assert.equal(judged.results[1].skippedCapped, true);
    assert.ok(Math.abs(judged.totalUsd - 0.00012) < 1e-10, JSON.stringify(judged));

    const transfer = "settings/transfer/",
      passphrase = "stage-only\u0301-accented-pass",
      selection = { connectionIds: [connection.id], passphrase };
    await post(transfer + "export", selection, 400);
    const archive = await post(transfer + "export", {
      ...selection,
      acknowledgeCredentialExport: true,
    });
    assert.equal(archive.summary.providerNodes, 1);
    assert.ok(!JSON.stringify(archive).includes(sample));
    const { openSealedJson, sealJson } = await import("../../src/lib/transfer/sealedPayload.ts");
    const aad = "omniroute-provider-transfer:v1";
    const opened = await openSealedJson(archive.sealed, passphrase, aad);
    assert.equal(opened.providerConnections[0].apiKey, sample);
    const bundle = { ...archive, sealed: await sealJson(opened, passphrase, aad, 16384) };
    const previewed = await post(transfer + "preview", { bundle, passphrase });
    assert.equal(previewed.summary.counts.identical, 2);
    assert.ok(!JSON.stringify(previewed).includes(sample));
    const corrupt = {
      ...bundle,
      sealed: { ...bundle.sealed, tag: randomBytes(16).toString("base64") },
    };
    await post(transfer + "import", { bundle: corrupt, passphrase }, 400);
    db.prepare("DELETE FROM provider_connections WHERE id=?").run(connection.id);
    const restored = await post(transfer + "import", { bundle, passphrase });
    assert.deepEqual(restored.applied, { providerNodes: 0, providerConnections: 1, skipped: 1 });
    assert.ok(!JSON.stringify(restored).includes(sample));
    assert.match(
      db
        .prepare(
          "SELECT api_key FROM provider_connections WHERE provider=? AND name='stage-provider'"
        )
        .get(node.id).api_key,
      /^enc:v1:/
    );

    const docsResponse = await nativeFetch(
      origin + "/docs/api/search?query=quick%20start&limit=30"
    );
    assert.equal(docsResponse.status, 200);
    assert.ok((await docsResponse.json()).some((d) => d.url.includes("QUICK-START")));
    const widget = (headers) => nativeFetch(origin + "/embed/quota", { headers });
    const ancestor = "https://panel.example.org";
    assert.equal((await widget({ origin: ancestor })).status, 403);
    assert.equal(
      (await widget({ origin: ancestor, referer: "https://other.example.org/", cookie })).status,
      403
    );
    const frame = await widget({ referer: ancestor + "/stats", cookie });
    assert.equal(frame.status, 200);
    assert.ok(frame.headers.get("content-security-policy").includes("frame-ancestors " + ancestor));
    assert.match(await frame.text(), /\(codex\)/);

    const installedPlugin = await post(
      "plugins/marketplace/install",
      { name: "theme-manager", version: "1.0.0" },
      201
    );
    assert.equal(installedPlugin.version, "1.0.0");
    await post("plugins/marketplace/install", { name: "theme-manager" }, 409);
    const cloudInput = {
      model: demo,
      request: { contents: [{ role: "user", parts: [{ text: "cloudcode-test" }] }] },
    };
    await post("v1/antigravity", cloudInput, 403, apiHeaders);
    const cloudcode = await call("v1/antigravity", "POST", cloudInput, {
      authorization: "Bearer " + secondary.key,
    });
    const cloudText = await cloudcode.text();
    assert.equal(cloudcode.status, 200, cloudText.slice(0, 200));
    assert.match(cloudText, /"response":\{"candidates":/);
    assert.ok(cloudText.includes("cloud-test-result"));
    db.exec(
      "INSERT INTO provider_connections(id,provider,auth_type,api_key,created_at,updated_at) VALUES('cursor-test','cursor-api','apikey','crsr_dummy',datetime('now'),datetime('now'))"
    );
    const rpc = "cursor-cli/aiserver.v1.Demo/Example";
    const cliSession = await post("cursor-cli/auth/exchange_user_api_key", {}, 200, {
      authorization: "Bearer " + secondary.key,
    });
    const cliHeaders = { authorization: "Bearer " + cliSession.accessToken };
    await get(rpc, "GET", 401, undefined, apiHeaders);
    for (const method of ["GET", "POST"])
      assert.deepEqual(
        await get(
          rpc,
          method,
          200,
          method === "POST" ? { message: "test" } : undefined,
          cliHeaders
        ),
        { method, verified: true }
      );
    db.prepare("UPDATE api_keys SET is_active=0 WHERE id=?").run(secondary.id);
    await get(rpc, "GET", 401, undefined, cliHeaders);

    db.prepare(
      "INSERT INTO provider_connections(id,provider,auth_type,provider_specific_data,created_at,updated_at) VALUES ('web-test','chatgpt-web-codex','apikey',?,datetime('now'),datetime('now'))"
    ).run(JSON.stringify({ connectorName: "demo", proAvailable: true }));
    const doctor = (await get("providers/web-test/chatgpt-web-codex-doctor")).status;
    assert.equal(doctor.connector.ready, true);
    assert.equal(doctor.proAvailable, true);
    assert.equal(doctor.login.ready, false);

    const portable = {
      providerNodes: [],
      providerConnections: [
        {
          sourceId: "stage-portable",
          provider: "openai",
          authType: "apikey",
          name: "sealed-stage",
          apiKey: randomBytes(24).toString("base64url"),
        },
      ],
    };
    const sharedBundle = {
      format: "omniroute-provider-transfer",
      version: 1,
      sealed: await sealJson(portable, passphrase, aad, 16384),
    };
    await compare("settings/transfer/preview", "POST", 200, { bundle: sharedBundle, passphrase });
    await compare("settings/transfer/import", "POST", 200, {
      bundle: sharedBundle,
      passphrase,
      decisions: { "connection:stage-portable": "skip" },
    });
    assert.deepEqual(errors, []);
  } finally {
    server.closeAllConnections();
    server.close();
  }
}
