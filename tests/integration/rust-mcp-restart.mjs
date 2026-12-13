import assert from "node:assert/strict";
import { POST } from "../../src/app/api/mcp/restart/route.ts";
import { updateSettings } from "../../src/lib/db/settings.ts";

export async function checkMcpRestart({ base, cookie, jwt }) {
  const endpoint = base + "/api/mcp/restart";
  const rpc = {
    method: "initialize",
    jsonrpc: "2.0",
    id: 1,
    params: {
      protocolVersion: "2025-03-26",
      capabilities: {},
      clientInfo: { name: "check", version: "1" },
    },
  };
  const headers = { cookie, "content-type": "application/json" };
  const post = (url, data, method = "POST") =>
    fetch(base + url, { method, headers, body: JSON.stringify(data) });
  const status = async () =>
    (await (await fetch(base + "/api/mcp/status", { headers })).json()).httpTransport;
  const set = async (mcpEnabled, mcpTransport) => {
    const patch = { mcpEnabled, mcpTransport };
    await updateSettings(patch);
    const response = await post("/api/settings", patch, "PATCH");
    assert.equal(response.status, 200);
    await response.text();
  };
  const restart = (headers) => fetch(endpoint, { method: "POST", headers });
  let checks = 0;
  async function compare(code, auth = headers) {
    const expected = await POST(
      new Request(endpoint, { method: "POST", headers: { cookie: "auth_token=" + jwt } })
    );
    const actual = await restart(auth);
    const body = await actual.json();
    assert.equal(actual.status, code, JSON.stringify(body));
    const reference = await expected.json();
    assert.equal(expected.status, code, JSON.stringify(reference));
    assert.deepEqual(body, reference);
    if (code === 200) assert.deepEqual(await status(), body.httpTransport);
    checks++;
  }
  const key = async (scope) => {
    const response = await post("/api/keys", { name: "MCP restart " + scope, scopes: [scope] });
    const data = await response.json();
    assert(data.key);
    return { authorization: "Bearer " + data.key };
  };
  const connect = await key("mcp:connect"),
    limited = await key("read:compression");
  assert.equal((await restart({})).status, 401);
  await set(false, "stdio");
  await compare(409);
  await set(true, "stdio");
  await compare(501);
  await set(true, "streamable-http");
  const init = async () => {
    const res = await post("/api/mcp/stream", rpc);
    assert.equal(res.status, 200);
    await res.text();
    const id = res.headers.get("mcp-session-id");
    assert(id);
    return { ...headers, "mcp-session-id": id };
  };
  const first = await init(),
    second = await init();
  const stream = await fetch(base + "/api/mcp/stream", {
    headers: first,
    signal: AbortSignal.timeout(8000),
  });
  const reader = stream.body.getReader();
  assert.equal((await reader.read()).done, false);
  assert.equal((await restart(limited)).status, 403);
  const live = await status();
  assert.equal(live.sessionCount, 2);
  assert.equal(live.startedAt, live.oldestSessionAt);
  assert(live.oldestSessionAt <= live.newestSessionAt);
  await compare(200, connect);
  assert.equal((await reader.read()).done, true);
  for (const h of [first, second]) {
    assert.equal(
      (await fetch(base + "/api/mcp/stream", { headers: h, method: "DELETE" })).status,
      404
    );
  }
  await init();
  await compare(200);
  await set(true, "sse");
  const legacy = await fetch(base + "/api/mcp/sse", { headers, signal: AbortSignal.timeout(8000) });
  const events = legacy.body.getReader();
  const url = new TextDecoder().decode((await events.read()).value).match(/data: (\S+)/)?.[1];
  assert(url?.startsWith("/api/mcp/sse?sessionId="));
  assert.equal((await status()).transport, "sse");
  await compare(200);
  assert.equal((await events.read()).done, true);
  assert.equal((await post(url, rpc)).status, 404);
  await compare(200);
  await set(false, "stdio");
  console.log(checks + " paired MCP restart checks, active SSE and HTTP sessions closed");
}
