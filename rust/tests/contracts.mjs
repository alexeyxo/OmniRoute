import assert from "node:assert/strict";
import { writeFile, readFile } from "node:fs/promises";
import { join } from "node:path";
export async function contracts({ request, root, cookie, provider, data: dir }) {
  const put = (url, body) => request(url, body, true, "PUT");
  const del = (url) => request(url, undefined, true, "DELETE");
  const api = (path, options = {}) =>
    fetch(root + path, { signal: AbortSignal.timeout(6000), ...options });
  const kiro = await request("/api/translator/translate", {
    step: "direct",
    targetFormat: "kiro",
    body: { model: "kr/claude-sonnet-4.5", messages: [{ role: "user", content: "hello" }] },
  });
  assert.equal(
    kiro.result.conversationState.currentMessage.userInputMessage.modelId,
    "claude-sonnet-4.5"
  );
  assert.equal((await request("/api/translator/detect", { body: kiro.result })).format, "kiro");
  assert.equal(
    (
      await request("/api/translator/detect", {
        body: {
          messages: [
            { role: "user", content: [{ type: "text", text: "look" }, { type: "image" }] },
          ],
        },
      })
    ).format,
    "claude"
  );
  const allowed = "https://client.example";
  const preflight = (path, origin) =>
    api(path, { method: "OPTIONS", headers: { origin, "access-control-request-method": "POST" } });
  assert.equal(
    (await preflight("/api/v1/chat/completions", allowed)).headers.get(
      "access-control-allow-origin"
    ),
    allowed
  );
  assert.equal(
    (await preflight("/api/v1/chat/completions", "https://untrusted.example")).status,
    403
  );
  assert.equal((await preflight("/api/settings", allowed)).status, 403);
  assert.equal((await api("/v1/models", { headers: { cookie, origin: allowed } })).status, 401);
  const agent = {
    id: "Local Agent",
    name: "Custom",
    binary: "omni-example-not-installed",
    versionCommand: "omni-example-not-installed --version",
  };
  const agents = "/api/acp/agents";
  assert.equal((await request(agents, agent)).added.id, "local-agent");
  assert.equal((await request(agents)).summary.custom, 1);
  assert.equal((await request(agents, { action: "refresh" })).refreshed, true);
  assert.equal((await del(agents + "?id=local-agent")).removed, "local-agent");
  assert.equal((await request(agents)).summary.custom, 0);
  const stream = "/api/mcp/stream";
  const init = await api(stream, {
    method: "POST",
    headers: { cookie, "content-type": "application/json" },
    body: JSON.stringify({ jsonrpc: "2.0", id: 2, method: "initialize" }),
  });
  const session = init.headers.get("mcp-session-id");
  assert.ok(session);
  assert.ok((await init.json()).result.capabilities.tools);
  const headers = { cookie, "mcp-session-id": session };
  const response = await api(stream, { headers });
  assert.match(response.headers.get("content-type"), /text\/event-stream/);
  const reader = response.body.getReader();
  assert.match(new TextDecoder().decode((await reader.read()).value), /connected/);
  const closed = await api(stream, { headers, method: "DELETE" });
  assert.equal(closed.status, 200);
  assert.equal(closed.headers.get("mcp-session-id"), session);
  assert.equal((await reader.read()).done, true);
  assert.equal((await api(stream, { headers })).status, 404);
  const legacy = "/api/settings/proxy";
  const proxy = { host: "127.0.0.1", port: 12345, username: "local", password: "example" };
  const saved = await put(legacy, { level: "provider", id: "sample", proxy });
  assert.equal(saved.providers.sample.password, "***");
  assert.equal((await request(legacy)).providers.sample.password, "***");
  assert.equal((await del(legacy + "?level=provider&id=sample")).providers.sample, undefined);
  for (const [endpoint, type] of [
    ["embeddings", "embedding"],
    ["images/generations", "image"],
    ["videos/generations", "video"],
    ["music/generations", "music"],
  ]) {
    const modelId = "fixture-" + type;
    await request("/api/provider-models", {
      provider,
      modelId,
      supportedEndpoints: [endpoint.split("/")[0]],
    });
    const { data } = await request("/api/v1/" + endpoint);
    assert.ok(
      data.some((x) => x.id === provider + "/" + modelId),
      endpoint
    );
    assert.ok(data.length && data.every((x) => x.type === type && x.id && x.owned_by));
  }
  await request("/api/provider-models", {
    provider,
    modelId: "vector",
    supportedEndpoints: ["embeddings"],
  });
  assert.ok((await request("/v1/embeddings")).data.some((x) => x.id === provider + "/vector"));
  assert.equal(
    (await put("/api/models", { model: "local-test", alias: "test/model" })).success,
    true
  );
  assert.equal((await request("/api/models/alias")).aliases["local-test"], "test/model");
  await del("/api/models/alias?alias=local-test");
  const scheduled = await request("/api/usage/provider-limits");
  assert.equal(scheduled.intervalMinutes, 70);
  const manual = await request("/api/usage/provider-limits", {});
  assert.equal(manual.total, 0);
  assert.equal(manual.lastAutoSyncAt, scheduled.lastAutoSyncAt);
  assert.equal(
    (await request("/api/models/availability", { provider, model: "unknown" })).removed,
    false
  );
  assert.ok((await request("/api/models/availability")).models);
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(join(dir, "storage.sqlite"));
  try {
    db.exec(
      "INSERT INTO provider_connections(id,provider,auth_type,name,access_token,provider_specific_data,is_active,expires_at,created_at,updated_at) VALUES('kiro-fixture','kiro','oauth','fixture','fake','{}',1,datetime('now','+1 hour'),datetime('now'),datetime('now'))"
    );
    const hasKiro = async () =>
      (await request("/v1/models")).data.some((m) => m.id === "kr/claude-sonnet-4.5");
    assert.equal(await hasKiro(), true);
    const registry = await request("/api/providers/kiro-fixture/models");
    assert.equal(registry.source, "registry");
    assert.ok(registry.models.some((m) => m.id === "claude-sonnet-4.5"));
    db.exec(
      "UPDATE provider_connections SET expires_at=datetime('now','-1 hour') WHERE id='kiro-fixture'"
    );
    assert.equal(await hasKiro(), false);
  } finally {
    db.exec("DELETE FROM provider_connections WHERE id='kiro-fixture'");
    db.close();
  }
  const stats = "/api/combos/metrics";
  assert.ok((await request(stats)).metrics["test-combo"]);
  await del(stats + "?combo=test-combo");
  assert.equal((await request(stats)).metrics["test-combo"], undefined);
  const details = "/api/logs/detail",
    task = "/api/settings/task-routing",
    bg = "/api/settings/background-degradation";
  const body = { model: "test/model", messages: [{ role: "user", content: "write a function" }] };
  assert.equal((await request(task, { action: "detect", body })).taskType, "coding");
  assert.equal((await request(details, { enabled: true })).enabled, true);
  await put(task, { enabled: true, taskModelMap: { coding: "test/synced" } });
  const chat = "/v1/chat/completions";
  assert.equal((await request(chat, body)).model, "synced");
  assert.equal((await request(task)).stats.routed, 1);
  assert.equal((await request(task, { action: "reset-stats" })).stats.detected, 0);
  await put(task, { enabled: false });
  const logs = await request(details);
  assert.equal(logs.enabled, true);
  assert.equal(logs.total, 1);
  assert.match(JSON.stringify(logs.logs[0]), /write a function/);
  const logId = logs.logs[0].callLogId;
  const rows = await request("/api/usage/call-logs?status=ok&model=sync&search=chat");
  const entry = rows.find((row) => row.id === logId);
  assert.equal(entry.hasPipelineDetails, true);
  assert.equal(entry.pipelinePayloads, undefined);
  const card = await request("/api/usage/call-logs/" + logId);
  assert.deepEqual(card.tokens, entry.tokens);
  assert.equal(card.hasPipelineDetails, true);
  assert.equal(card.pipelinePayloads.providerRequest.model, "synced");
  assert.match(JSON.stringify(card.pipelinePayloads.clientRequest), /write a function/);
  const privateKey = await request("/api/keys", {
    name: "Private",
    noLog: true,
    allowedModels: ["test/*"],
  });
  const hidden = await api(chat, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      authorization: "Bearer " + privateKey.key,
      origin: allowed,
    },
    body: JSON.stringify({ ...body, messages: [{ role: "user", content: "private-example" }] }),
  });
  assert.equal(hidden.status, 200);
  assert.equal(hidden.headers.get("access-control-allow-origin"), allowed);
  await hidden.json();
  assert.equal((await request(details)).total, 1);
  await del("/api/keys/" + privateKey.id);
  await request(details, { enabled: false });
  await put(bg, { enabled: true, degradationMap: { "test/model": "test/synced" } });
  assert.equal((await request(chat, { ...body, max_tokens: 3 })).model, "synced");
  assert.equal((await request(bg)).stats.detected, 1);
  assert.equal((await request(bg, { action: "reset-stats" })).stats.detected, 0);
  await put(bg, { enabled: false });
  assert.equal((await request(details)).total, 1);
  const count = (await request("/api/usage/history")).totalRequests;
  assert.ok((await request("/api/settings/cache-metrics")).totalRequests > 0);
  assert.equal((await del("/api/settings/cache-metrics")).totalRequests, 0);
  assert.ok((await del("/api/cache/stats")).success);
  assert.equal((await request("/api/usage/history")).totalRequests, count);
  const envPath = "/api/system/env/repair";
  const current = "OLD_OAUTH_ID=keep\n";
  await writeFile(join(dir, ".env"), current);
  await writeFile(
    join(dir, ".env.example"),
    "# OAUTH PROVIDER CREDENTIALS\nOLD_OAUTH_ID=change\nTEST_OAUTH_CLIENT_ID=local\n# Provider User-Agent Overrides\nEXTRA_OAUTH_ID=skip\n"
  );
  assert.deepEqual((await request(envPath)).missingKeys, ["TEST_OAUTH_CLIENT_ID"]);
  const env = await request(envPath, {});
  assert.equal(env.added, 1);
  assert.equal(await readFile(env.backupPath, "utf8"), current);
  assert.equal((await request(envPath, {})).added, 0);
  const owner = await request("/api/keys", { name: "Skill test" });
  const run = (name, input) =>
    request("/api/skills/executions", { apiKeyId: owner.id, skillName: name, input });
  if (process.platform !== "win32") {
    const tunnel = "/api/tunnels/cloudflared";
    assert.equal((await request(tunnel)).running, false);
    const { status } = await request(tunnel, { action: "enable" });
    assert.equal(status.running, true);
    assert.match(status.targetUrl, /^http:\/\/127\.0\.0\.1:\d+$/);
    assert.equal(
      (await fetch(status.targetUrl + "/api/settings", { headers: { cookie } })).status,
      401
    );
    assert.equal(
      (await fetch(status.targetUrl + "/v1/models", { headers: { cookie } })).status,
      401
    );
    assert.equal(
      (
        await fetch(status.targetUrl + "/v1/models", {
          headers: { authorization: "Bearer " + owner.key },
        })
      ).status,
      200
    );
    const blocked = await fetch(status.targetUrl + "/api/settings", {
      headers: { cookie, authorization: "Bearer " + owner.key },
    });
    assert.equal(blocked.status, 401);
    assert.equal((await request(tunnel, { action: "disable" })).status.running, false);
  }
  await request("/api/settings", { skillsEnabled: true }, true, "PATCH");
  const skills = [];
  for (const name of ["file_read", "file_write"]) {
    const installed = await request("/api/skills/install", {
      name,
      apiKeyId: owner.id,
      handlerCode: name,
      schema: {},
    });
    assert.deepEqual(installed, { success: true, id: installed.id });
    skills.push(installed.id);
  }
  const input = { path: "local.txt", content: "private skill test" };
  assert.equal((await run("file_write", input)).execution.status, "success");
  assert.equal((await run("file_write", input)).execution.status, "error");
  assert.equal(
    (await run("file_read", { path: input.path })).execution.output.content,
    input.content
  );
  assert.equal((await run("file_read", { path: "../local.txt" })).execution.status, "error");
  const history = await request("/api/skills/executions");
  assert.equal(history.data.length, 4);
  const page = await request("/api/skills/executions?limit=2&page=2&apiKeyId=" + owner.id);
  assert.equal(page.totalPages, 2);
  assert.deepEqual(page.data, history.data.slice(2));
  assert.equal((await request("/api/skills/executions?apiKeyId=absent")).total, 0);
  for (const id of skills) await del("/api/skills/" + id);
  await del("/api/keys/" + owner.id);
  await request("/api/settings", { skillsEnabled: false }, true, "PATCH");
  console.log("Native API contracts passed");
}
