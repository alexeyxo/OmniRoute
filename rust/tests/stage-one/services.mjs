import { execFileSync } from "node:child_process";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";

export async function services({ native, home, upstream, post, get, run, raw, checks }) {
  const db = new DatabaseSync(join(home, "data/storage.sqlite"));
  try {
    for (const provider of ["openai", "comfyui", "serper-search"]) {
      if (native && provider !== "serper-search")
        db.prepare(
          "INSERT INTO provider_nodes(id,type,name,prefix,api_type,base_url,created_at,updated_at) VALUES(?,'openai-compatible',?,?,'chat',?,datetime('now'),datetime('now'))"
        ).run(provider, provider, provider, upstream + "/media");
      db.prepare(
        "INSERT INTO provider_connections(id,provider,name,auth_type,api_key,created_at,updated_at) VALUES(?,?,?,'apikey','test-only',datetime('now'),datetime('now'))"
      ).run("local-" + provider, provider, "Mock " + provider);
    }
  } finally {
    db.close();
  }
  const fresh = await get("models/openrouter-catalog");
  assert.equal(fresh.meta.source, "fresh");
  assert(!("cachedAt" in fresh.meta));
  const cached = await get("models/openrouter-catalog");
  assert.equal(cached.meta.source, "cache");
  assert(Number.isFinite(Date.parse(cached.meta.cachedAt)));
  assert.deepEqual(cached.data, fresh.data);
  const cases = [
    ["images/generations", { model: "openai/dall-e-3", prompt: "fixture" }],
    ["moderations", { model: "openai/omni-moderation-latest", input: "fixture" }],
    ["music/generations", { model: "comfyui/stable-audio-open", prompt: "fixture" }],
    ["videos/generations", { model: "comfyui/animatediff", prompt: "fixture" }],
  ];
  for (const [path, body] of cases) await post("v1/" + path, body);
  for (const [part, body] of [
    ["embeddings", { model: "text-embedding-3-small", input: "fixture" }],
    [
      "chat/completions",
      { model: "gpt-4o", messages: [{ role: "user", content: "fixture" }], stream: false },
    ],
    ["images/generations", { model: "dall-e-3", prompt: "fixture" }],
  ]) {
    await post("v1/providers/openai/" + part, body, "v1/providers/[provider]/" + part);
  }
  if (!native)
    await post("v1/search", { query: "local fixture", provider: "serper-search", max_results: 1 });
  else {
    const output = execFileSync(
      "/usr/bin/sandbox-exec",
      [
        "-f",
        "rust/tests/stage-one/network.sb",
        "cargo",
        "test",
        "--offline",
        "--locked",
        "--lib",
        "search::tests::paired_search_contract",
        "--",
        "--exact",
        "--nocapture",
      ],
      { encoding: "utf8" }
    );
    const row = output.split("\n").find((line) => line.startsWith("PAIRED_SEARCH "));
    assert(row);
    checks.push({
      route: "POST /api/v1/search",
      ...JSON.parse(row.slice("PAIRED_SEARCH ".length)),
      handler: true,
    });
  }
  const rpc = {
    jsonrpc: "2.0",
    id: 41,
    method: "initialize",
    params: {
      protocolVersion: "2025-03-26",
      capabilities: {},
      clientInfo: { name: "fixture", version: "1" },
    },
  };
  await run("PATCH", "settings", { mcpEnabled: true, mcpTransport: "sse" });
  const headers = { accept: "application/json, text/event-stream" };
  const init = await raw("POST", "/api/mcp/sse", rpc, headers);
  const session = init.headers.get("mcp-session-id");
  const text = await init.text();
  const payload = JSON.parse(
    text
      .split(/\r?\n/)
      .find((l) => l.startsWith("data:"))
      ?.slice(5) ?? text
  );
  assert(session && payload.id === 41 && payload.result?.capabilities?.tools);
  assert.match(text, /^event: *message/m);
  assert.equal(text.split(/\r?\n/).filter((l) => l.startsWith("data:")).length, 1);
  checks.push({
    route: "POST /api/mcp/sse",
    status: init.status,
    mime: init.headers.get("content-type").split(";")[0],
    headers: { session: !!session, noCache: /no-cache/.test(init.headers.get("cache-control")) },
    v: payload,
  });
  const live = raw("GET", "/api/mcp/sse", undefined, {
    "mcp-session-id": session,
    accept: "text/event-stream",
  }).catch((e) => e);
  await delay(350);
  await run("PATCH", "settings", { mcpTransport: "streamable-http" });
  const close = await raw("POST", "/api/mcp/stream", rpc, headers);
  await close.text();
  const r = await live;
  assert.equal(r.status, 200);
  if (r.status)
    checks.push({
      route: "GET /api/mcp/sse",
      status: r.status,
      mime: r.headers.get("content-type").split(";")[0],
      headers: { noCache: /no-cache/.test(r.headers.get("cache-control")) },
      v: {},
    });
  await r.body?.cancel();
  const request = raw("POST", "/a2a", {
    jsonrpc: "2.0",
    id: 9,
    method: "message/stream",
    params: {
      skill: "smart-routing",
      metadata: { model: "bench/synthetic" },
      message: { role: "user", content: "slow-stage-one" },
    },
  })
    .then((r) => r.text())
    .catch(() => null);
  let task;
  for (let i = 0; i < 40 && !task; i++) {
    await delay(30);
    const list = await (await raw("GET", "/api/a2a/tasks?state=working")).json();
    task = list.tasks?.find((t) => t.state === "working");
  }
  assert(task, "expected a working A2A task");
  const result = await post("a2a/tasks/" + task.id + "/cancel", {}, "a2a/tasks/[id]/cancel");
  assert.equal(result.task.id, task.id);
  assert.equal(result.task.state, "cancelled");
  const events = await request;
  assert(events, "A2A stream was interrupted");
  const states = events
    .split(/\r?\n/)
    .filter((l) => l.startsWith("data:"))
    .map((l) => JSON.parse(l.slice(5)).params?.task?.state)
    .filter(Boolean);
  if (native) {
    const end = events
      .split("\n\n")
      .filter((frame) => frame.startsWith("data: "))
      .map((frame) => JSON.parse(frame.slice(6)))
      .at(-1);
    assert.deepEqual(end.params.task, { id: task.id, state: "cancelled" });
    const stats = await (await raw("GET", "/api/a2a/status")).json();
    assert.equal(stats.tasks.counts.cancelled, 1);
    assert.equal(stats.tasks.activeStreams, 0);
  }
  checks.at(-1).terminal = states.at(-1);
}
