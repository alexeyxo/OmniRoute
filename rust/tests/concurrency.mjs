import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";

const path = "admin/concurrency";
const reset = "?action=reset-semaphores";
export async function checkConcurrency({ api, base, cookie }) {
  const ref = await import("../../src/app/api/admin/concurrency/route.ts");
  const denied = await api(path);
  assert.equal(denied.status, 401);
  assert.equal(denied.headers.get("cache-control"), "private, no-store");
  for (const [method, suffix] of [
    ["GET", ""],
    ["POST", ""],
    ["POST", "?action=bogus"],
    ["POST", reset],
    ["GET", ""],
  ]) {
    const options = { method, headers: { cookie } };
    const expected = await ref[method](new Request(base + "/api/" + path + suffix, options));
    const response = await api(path + suffix, options);
    assert.equal(response.status, expected.status);
    assert.equal(response.headers.get("cache-control"), expected.headers.get("cache-control"));
    const [a, b] = await Promise.all([response.json(), expected.json()]);
    if (method === "GET") {
      assert.ok(Math.abs(Date.parse(a.timestamp) - Date.parse(b.timestamp)) < 5000);
      a.timestamp = b.timestamp;
    }
    assert.deepEqual(a, b);
  }
  console.log("5 paired concurrency admin responses and management access passed");
}

export async function checkQueue({
  api,
  headers,
  base,
  connection,
  provider,
  create,
  received,
  streams,
}) {
  const gate = await import("../../open-sse/services/accountSemaphore.ts");
  const config = { maxConcurrent: 2, rateLimitOverrides: { modelConcurrency: { model: 1 } } };
  async function change(body, status = 200) {
    const res = await api("providers/" + connection, {
      method: "PUT",
      headers,
      body: JSON.stringify(body),
    });
    const data = await res.json();
    assert.equal(res.status, status, JSON.stringify(data).slice(0, 100));
    return data.connection;
  }
  await change({ rateLimitOverrides: { modelConcurrency: { model: 0 } } }, 400);
  const updated = await change(config);
  assert.deepEqual(updated.rateLimitOverrides, config.rateLimitOverrides);
  assert.equal(updated.maxConcurrent, 2);
  const { key } = await create("keys", { name: "Concurrent test" });
  const request = (content) =>
    fetch(base + "/v1/chat/completions", {
      method: "POST",
      headers: { "content-type": "application/json", authorization: "Bearer " + key },
      body: JSON.stringify({
        model: "rules/model",
        messages: [{ role: "user", content }],
        stream: true,
      }),
      signal: AbortSignal.timeout(12000),
    });
  const account = provider + ":" + connection,
    model = account + ":model:model";
  const requirements = [
    { key: account, maxConcurrency: 2 },
    { key: model, maxConcurrency: 1 },
  ];
  const stats = async () => (await (await api(path, { headers })).json()).semaphores;
  const before = received.length;
  const release = await gate.acquireMany(requirements);
  let pending;
  try {
    const active = await request("hold-concurrency-stream");
    assert.equal(active.status, 200);
    assert.match(active.headers.get("content-type"), /^text\/event-stream/);
    const reader = active.body.pipeThrough(new TextDecoderStream()).getReader();
    let output = "";
    while (!output.includes("\n\n")) {
      const chunk = await reader.read();
      assert.ok(!chunk.done, "SSE ended before its first event");
      output += chunk.value;
    }
    assert.match(output, /"content":"open"/);
    assert.equal(streams.length, 1);
    assert.deepEqual(await stats(), gate.getStats());
    pending = request("blocked-concurrency-stream");
    const refPending = gate.acquireMany(requirements).catch((err) => err.code);
    let snapshot;
    for (let i = 0; i < 100; i++) {
      snapshot = await stats();
      if (snapshot[model]?.queued === 1) break;
      await delay(25);
    }
    assert.equal(
      streams[0].destroyed,
      false,
      "The upstream SSE socket closed while waiting for the queue"
    );
    assert.deepEqual(snapshot, gate.getStats());
    assert.equal(snapshot[account].running, 1);
    assert.equal(received.length, before + 1);
    const cleared = await api(path + reset, { method: "POST", headers });
    assert.equal(cleared.status, 200);
    await cleared.text();
    gate.resetAll();
    assert.equal(await refPending, "SEMAPHORE_RESET");
    const rejected = await pending;
    assert.equal(rejected.status, 429);
    await rejected.text();
    assert.equal(received.length, before + 1);
    assert.deepEqual(await stats(), {});
    streams[0].end("data: [DONE]\n\n");
    for (;;) {
      const chunk = await reader.read();
      if (chunk.done) break;
      output += chunk.value;
    }
    assert.ok(output.includes("[DONE]"));
    const resumed = await request("after-concurrency-reset");
    assert.equal(resumed.status, 200);
    await resumed.text();
    assert.equal(received.length, before + 2);
    assert.deepEqual(await stats(), {});
    console.log(
      "SSE holds slots, queued model and account match TypeScript, reset and recovery passed"
    );
  } finally {
    release();
    gate.resetAll();
    for (const r of streams) if (!r.writableEnded) r.end();
    await pending?.catch(() => {});
    await change({ maxConcurrent: null, rateLimitOverrides: null });
  }
}
