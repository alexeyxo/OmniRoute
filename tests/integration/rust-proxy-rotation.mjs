import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";
import { start, shutdown } from "./rust-server-fixture.mjs";

const servers = [];
const hits = [];
async function endpoint(name) {
  const s = createServer(async (req, res) => {
    let body = "";
    for await (const part of req) body += part;
    const url = new URL(req.url, "http://127.0.0.1/");
    if (url.pathname !== "/v1/chat/completions") {
      res.writeHead(404);
      res.end();
      return;
    }
    hits.push({ name, absolute: req.url.startsWith("http://"), model: JSON.parse(body).model });
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        id: "chat-fixture",
        object: "chat.completion",
        model: "demo",
        choices: [
          { index: 0, message: { role: "assistant", content: name }, finish_reason: "stop" },
        ],
        usage: { prompt_tokens: 1, completion_tokens: 1, total_tokens: 2 },
      })
    );
  });
  servers.push(s);
  s.listen(0, "127.0.0.1");
  await once(s, "listening");
  return s.address().port;
}
let db;
try {
  const [origin, a, b] = await Promise.all(["direct", "a", "b"].map(endpoint));
  const send = await start(true);
  const request = async (path, body, method = "POST", headers = {}) => {
    const r = await send(path, method, body, headers);
    assert.ok(
      r.status >= 200 && r.status < 300,
      path + " " + r.status + " " + (r.value?.error?.message || "")
    );
    return r.value;
  };
  const { node } = await request("/api/provider-nodes", {
    name: "Local proxy test",
    prefix: "pooltest",
    apiType: "chat",
    baseUrl: "http://127.0.0.1:" + origin + "/v1",
  });
  const { connection } = await request("/api/providers", {
    provider: node.id,
    name: "test",
    apiKey: "synthetic",
  });
  const { key } = await request("/api/keys", { name: "rotation" });
  const { results } = await request("/api/settings/proxies/bulk-import", {
    items: [a, b].map((port, i) => ({ name: "local" + i, type: "http", host: "127.0.0.1", port })),
  });
  const pool = "/api/settings/proxies/pool";
  const scope = { scope: "account", scopeId: connection.id };
  for (const p of results) await request(pool, { ...scope, proxyId: p.id }, "PUT");
  db = new DatabaseSync(join(send.home, "data/storage.sqlite"));
  db.exec("PRAGMA busy_timeout=5000");
  const strategy = (strategy) =>
    request(pool, { ...scope, strategy, stickyWindowMinutes: 5 }, "PATCH");
  let n = 0;
  const chat = async (session, metadata) => {
    const r = await request(
      "/api/v1/chat/completions",
      { model: "pooltest/demo", messages: [{ role: "user", content: "Request " + ++n }], metadata },
      "POST",
      { authorization: "Bearer " + key, ...(session ? { "x-session-id": session } : {}) }
    );
    return r.choices[0].message.content;
  };
  await strategy("round-robin");
  assert.equal(await chat(), "a");
  await request(
    "/api/settings/proxies/assignments?resolveConnectionId=" + connection.id,
    undefined,
    "GET"
  );
  assert.equal(await chat(), "b");
  const burst = await Promise.all(Array.from({ length: 8 }, () => chat()));
  assert.deepEqual(burst.sort(), ["a", "a", "a", "a", "b", "b", "b", "b"]);
  const state = () =>
    db
      .prepare(
        "SELECT cursor,rotated_at FROM proxy_scope_rotation WHERE scope='account' AND scope_id=?"
      )
      .get(connection.id);
  assert.equal(state().cursor, 10);
  if (process.argv.includes("--load")) {
    // Use only the two synthetic loopback proxies. Disable provider pacing
    // on this fixture so that the burst actually contends for the cursor.
    await request("/api/rate-limits", { connectionId: connection.id, enabled: false });
    const clients = 32;
    const waves = 32;
    const first = hits.length;
    const count = db.prepare(
      "SELECT count(*) n FROM proxy_logs WHERE connection_id=? AND proxy_port=? AND status='success'"
    );
    const before = [a, b].map((port) => count.get(connection.id, port).n);
    for (let i = 1; i <= waves; i++) {
      const replies = await Promise.all(Array.from({ length: clients }, () => chat()));
      assert.equal(replies.filter((x) => x === "a").length, clients / 2);
      assert.equal(replies.filter((x) => x === "b").length, clients / 2);
      assert.equal(state().cursor, 10 + i * clients);
    }
    assert.equal(hits.length - first, clients * waves);
    assert(hits.slice(first).every((h) => h.absolute && h.name !== "direct"));
    for (const [i, port] of [a, b].entries()) {
      assert.equal(count.get(connection.id, port).n - before[i], (clients * waves) / 2);
    }
    console.log("Verified 1024 rotated requests at 32 clients, 512 successes per proxy");
  }
  await strategy("sticky");
  assert.equal(await chat(), "b");
  assert.equal(await chat(), "b");
  db.prepare(
    "UPDATE proxy_scope_rotation SET rotated_at='2000-01-01T00:00:00Z' WHERE scope_id=?"
  ).run(connection.id);
  assert.equal(await chat(), "a");
  await strategy("session");
  process.env.DATA_DIR = join(send.home, "reference-data");
  process.env.HOME = send.home;
  const { pickSessionCandidate } = await import("../../src/lib/db/proxies/rotation.ts");
  const { extractSessionAffinityKey } =
    await import("../../src/sse/services/sessionAffinityPin.ts");
  for (const sid of ["alpha", "beta", "charlie", "foo.4", "session:12", "@abc"]) {
    const k = extractSessionAffinityKey({}, new Headers({ "x-session-id": sid }));
    const winner = pickSessionCandidate(results, null, k);
    assert.equal(await chat(sid), winner.id === results[0].id ? "a" : "b");
  }
  const before = await chat("alpha");
  assert.equal(await chat("alpha"), before);
  assert.equal(
    await chat(null, { session_id: "stage" }),
    await chat(null, { session_id: "stage" })
  );
  assert.equal(state().cursor, 0);
  await strategy("random");
  for (let i = 0; i < 3; i++) assert.ok(["a", "b"].includes(await chat()));
  await strategy("latency");
  db.prepare("UPDATE proxy_logs SET latency_ms=CASE WHEN proxy_port=? THEN 1 ELSE 300 END").run(b);
  assert.equal(await chat(), "b");
  db.prepare("UPDATE proxy_registry SET status='inactive' WHERE port=?").run(b);
  assert.equal(await chat(), "a");
  db.prepare("UPDATE proxy_registry SET status='inactive' WHERE port=?").run(a);
  const held = hits.length;
  await assert.rejects(chat(), /chat\/completions 5\d\d/);
  assert.equal(hits.length, held);
  assert.ok(hits.every((h) => h.absolute && h.model === "demo" && h.name !== "direct"));
  const toggle = async (flag) => {
    const row = await request("/api/providers/" + connection.id, { proxyEnabled: flag }, "PUT");
    assert.equal(row.connection.proxyEnabled, flag);
  };
  await toggle(false);
  assert.equal(await chat(), "direct");
  await toggle(true);
  await assert.rejects(chat(), /chat\/completions 5\d\d/);
  assert.equal(hits.length, held + 1);
  db.exec("UPDATE proxy_registry SET status='active'");
  await request(pool, { scope: "global", proxyId: results[0].id }, "PUT");
  await request(pool, { scope: "provider", scopeId: node.id, proxyId: results[1].id }, "PUT");
  const remove = async (assignment, proxyId) => {
    const removed = await request(pool, { ...assignment, proxyId }, "DELETE");
    assert.equal(removed.removed, true);
  };
  await remove(scope, results[1].id);
  assert.equal(await chat(), "a");
  await remove(scope, results[0].id);
  assert.equal(await chat(), "b");
  await remove({ scope: "provider", scopeId: node.id }, results[1].id);
  assert.equal(await chat(), "a");
  await request(pool, { scope: "global", proxyId: results[1].id }, "PUT");
  assert.equal(await chat(), "a");
  assert.equal(await chat(), "b");
  assert.equal(hits.filter((h) => h.name === "direct").length, 1);
  console.log(
    "Verified round-robin, burst, sticky expiry, sessions, random, latency, unavailable pool and scope priority",
    hits.length
  );
} finally {
  db?.close();
  for (const s of servers) {
    s.closeAllConnections();
    s.close();
  }
  await shutdown();
}
