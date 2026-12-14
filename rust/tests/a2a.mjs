import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";
export async function check({ root, cookie, request, provider }) {
  const url = root + "/a2a";
  const headers = { cookie, "content-type": "application/json" };
  const rpc = (method, params) => ({ jsonrpc: "2.0", id: 2, method, params });
  const call = (method, params) => request("/a2a", rpc(method, params));
  const send = (params, method = "message/stream") =>
    fetch(url, {
      method: "POST",
      headers,
      body: JSON.stringify(rpc(method, params)),
      signal: AbortSignal.timeout(10000),
    });
  const read = async (res) => {
    assert.match(res.headers.get("content-type"), /^text\/event-stream/);
    return (await res.text())
      .split("\n")
      .filter((l) => l.startsWith("data:"))
      .map((l) => JSON.parse(l.slice(5)));
  };
  await request("/api/settings", { a2aEnabled: true }, true, "PATCH");
  const status = await request("/api/a2a/status");
  assert.equal(status.enabled, true);
  assert.equal(status.capabilities.streaming, true);
  const params = {
    message: { parts: [{ kind: "text", text: "A2A demo" }] },
    metadata: { model: "test/synced" },
  };
  const v1 = await call("SendMessage", {
    ...params,
    message: { ...params.message, contextId: "v1-chat" },
  });
  assert.equal(v1.result.task.status.message.parts[0].text, "hi");
  assert.equal(v1.result.task.contextId, "v1-chat");
  const streamed = await read(await send(params, "SendStreamingMessage"));
  assert.deepEqual(streamed[0].params.chunk, { type: "text", content: "hi" });
  assert.equal(streamed.at(-1).params.task.state, "completed");
  const events = await read(await send(params));
  assert.equal(events.length, 2);
  assert.equal(events[0].method, "message/stream");
  assert.deepEqual(events[0].params.chunk, { type: "text", content: "hi" });
  assert.equal(events[1].params.task.state, "completed");
  assert.equal(events[1].params.metadata.resilience_trace[0].provider, provider);
  const taskId = events[1].params.task.id;
  const stored = (await call("tasks/get", { taskId })).result.task;
  assert.equal(stored.artifacts[0].content, "hi");
  assert.deepEqual(
    stored.events.map((e) => e.state),
    ["submitted", "working", "completed"]
  );
  assert.equal(stored.state, "completed");
  assert.equal(Date.parse(stored.expiresAt) - Date.parse(stored.createdAt), 300000);
  const owner = await request("/api/keys", { name: "A2A isolated", allowedModels: ["other/*"] });
  async function keyed(method, params) {
    const res = await fetch(url, {
      method: "POST",
      headers: { "content-type": "application/json", authorization: "Bearer " + owner.key },
      body: JSON.stringify(rpc(method, params)),
    });
    return await res.json();
  }
  assert.ok((await keyed("tasks/get", { taskId })).error);
  assert.equal((await keyed("message/send", params)).error.code, -32603);
  const quota = (content) => ({ skill: "quota-management", message: { content } });
  assert.equal((await keyed("message/send", quota("summary"))).result.metadata.providerCount, 0);
  await request("/api/keys/" + owner.id, undefined, true, "DELETE");
  for (const [query, kind] of [
    ["ranking", "ranking"],
    ["free", "free_suggestion"],
    ["summary", "summary"],
  ]) {
    const { result } = await call("message/send", quota(query));
    assert.equal(result.metadata.queryType, kind);
    if (kind === "ranking") assert.ok(result.metadata.providers.includes(provider));
  }
  const pending = send({ ...params, message: { content: "A2A cancel fixture" } });
  let working;
  for (let i = 0; i < 60 && !working; i++) {
    await delay(30);
    working = (await request("/api/a2a/tasks?state=working")).tasks.find(
      (t) => t.state === "working"
    );
  }
  assert.ok(working);
  const before = (await request("/api/a2a/status")).tasks;
  assert.equal(before.activeStreams, 1);
  assert.equal(before.counts.working, 1);
  assert.equal((await call("tasks/cancel", { taskId: working.id })).result.task.state, "cancelled");
  const end = await read(await pending);
  assert.equal(end.length, 1);
  assert.equal(end[0].params.task.state, "cancelled");
  const after = (await request("/api/a2a/status")).tasks;
  assert.equal(after.activeStreams, 0);
  assert.equal(after.counts.working, 0);
  assert.equal(after.counts.cancelled, before.counts.cancelled + 1);
  assert.equal(after.counts.failed, before.counts.failed);
  assert(Number.isFinite(Date.parse(after.lastTaskAt)));
  console.log("A2A SSE, task ownership, cancellation and quota queries passed");
}
