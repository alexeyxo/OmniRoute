import assert from "node:assert/strict";
import { isDeepStrictEqual } from "node:util";
import { createHash } from "node:crypto";
import { applyCompressionAsync } from "../../open-sse/services/compression/strategySelector.ts";
import * as handlers from "../../open-sse/mcp-server/tools/compressionTools.ts";
import { flushCcrDurableWrites } from "../../open-sse/services/compression/engines/ccr/index.ts";

const hash = (text) => createHash("sha256").update(text).digest("hex").slice(0, 24);
export async function checkCcrChat({ base, cookie, send, settings, sent }) {
  await send("/api/settings", { mcpEnabled: true, mcpTransport: "streamable-http" }, "PATCH");
  const scopes = ["read:compression", "write:compression"];
  const first = await send("/api/keys", { name: "CCR first", scopes });
  const second = await send("/api/keys", { name: "CCR second", scopes });
  const reader = await send("/api/keys", { name: "CCR reader", scopes: ["read:compression"] });
  const none = await send("/api/keys", { name: "CCR no scopes" });
  const config = await settings({
    engines: { ccr: { enabled: true }, rtk: { enabled: false } },
    ccr: { minChars: 600, retrievalRampFactor: 2 },
  });
  const credential = (key) => (key ? { authorization: "Bearer " + key.key } : { cookie });
  let n = 0,
    roundTrips = 0,
    calls = 0;
  async function rpc(key, method, params = {}, status = 200) {
    const response = await fetch(base + "/api/mcp/stream", {
      method: "POST",
      headers: { "content-type": "application/json", ...credential(key) },
      body: JSON.stringify({ jsonrpc: "2.0", id: ++n, method, params }),
    });
    const body = await response.json();
    assert.equal(response.status, status, JSON.stringify(body).slice(0, 160));
    return body;
  }
  const tool = (op, args) => ({ name: "omniroute_ccr_" + op, arguments: args });
  const withoutTimes = (output) =>
    JSON.parse(
      JSON.stringify(output, (name, value) => {
        if (["createdAt", "lastAccessedAt", "expiresAt"].includes(name)) {
          assert(Number.isSafeInteger(value) && value > 0);
          return undefined;
        }
        return value;
      })
    );
  async function call(key, op, args = {}) {
    const handler = handlers["handleCcr" + op[0].toUpperCase() + op.slice(1) + "Tool"];
    const expected = await handler(args, { authInfo: { clientId: key.id } });
    const rust = await rpc(key, "tools/call", tool(op, args));
    assert.equal(rust.result?.isError, false, JSON.stringify(rust.error));
    const actual = JSON.parse(rust.result.content[0].text);
    assert.deepEqual(withoutTimes(actual), withoutTimes(expected), op + " #" + n);
    if (actual.metadata)
      assert.equal(
        actual.metadata.expiresAt - actual.metadata.createdAt,
        expected.metadata.expiresAt - expected.metadata.createdAt
      );
    calls++;
    return actual;
  }
  await rpc(none, "tools/list", {}, 403);
  await rpc({ key: "invalid-fixture" }, "tools/list", {}, 401);
  assert.equal((await rpc(first, "tools/list")).result.tools.length, 6);
  assert.equal((await rpc(reader, "tools/list")).result.tools.length, 4);
  assert.equal(
    (await rpc(reader, "tools/call", tool("store", { content: "denied" }))).error.code,
    -32003
  );
  assert.equal(
    (await rpc(first, "tools/call", { name: "omniroute_get_health", arguments: {} })).error.code,
    -32003
  );
  for (const args of [
    { hash: "wrong" },
    { hash: "x".repeat(24) },
    { hash: "a".repeat(24), principalId: second.id },
  ]) {
    assert.equal((await rpc(first, "tools/call", tool("retrieve", args))).error.code, -32602);
  }
  const name = "mcp__local__omniroute_ccr_retrieve";
  const tools = [
    { type: "function", function: { name, parameters: { type: "object", properties: {} } } },
  ];
  const text = "alpha 🎉 Привет\n".repeat(51);
  const messages = [{ role: "user", content: text }];
  async function chat(key, msgs, changed, options = {}) {
    const body = { model: "localrtk/demo", messages: msgs, tools, ...options.body };
    const pipeline = options.pipeline ?? [{ engine: "ccr" }];
    const ts = options.bypass
      ? { body }
      : await applyCompressionAsync(body, "stacked", {
          config: { ...config, stackedPipeline: pipeline },
          noLog: options.noLog,
          principalId: key?.id,
        });
    const request = options.bypass ? body : ts.body;
    const before = sent.length;
    const res = await fetch(base + "/v1/chat/completions", {
      method: "POST",
      headers: {
        ...credential(key),
        "content-type": "application/json",
        "x-omniroute-compression": options.header ?? "engine:ccr",
        ...options.headers,
      },
      body: JSON.stringify(body),
    });
    assert.equal(res.status, 200, (await res.text()).slice(0, 120));
    assert.equal(sent.length, before + 1);
    const got = sent.at(-1).messages;
    assert.deepEqual(
      got,
      JSON.parse(JSON.stringify(request.messages)),
      "CCR chat " + (roundTrips + 1)
    );
    assert.equal(!isDeepStrictEqual(got, msgs), changed, "change " + (roundTrips + 1));
    roundTrips++;
    return got;
  }
  const result = await chat(first, messages, true);
  assert(result[0].content.includes(name));
  const ref = { hash: hash(text) };
  assert(result[1].content.includes(ref.hash));
  assert.deepEqual(await send("/api/compression/retrieve", ref), { found: false });
  assert.equal((await call(second, "retrieve", ref)).found, false);
  assert.equal((await call(second, "inspect", ref)).found, false);
  assert.equal((await call(first, "inspect", ref)).found, true);
  assert.equal((await call(first, "retrieve", ref)).content, text);
  await chat(first, messages, false);
  await chat(second, messages, true, { header: "allow-lossy" });
  await chat(first, messages, false, { body: { tools: [] } });
  await chat(second, messages, false, {
    body: { tools: [{ name: "fakeomniroute_ccr_retrieve" }] },
  });
  await chat(
    second,
    [
      { role: "system", content: text },
      { role: "developer", content: text },
      { role: "user", content: "tiny" },
      { role: "tool", tool_call_id: "t", content: text },
    ],
    false
  );
  await chat(
    second,
    [
      {
        role: "user",
        content: [
          { type: "text", text },
          { type: "text", text: "small" },
        ],
      },
    ],
    true
  );
  await chat(first, result, false);
  await chat(first, messages, false, { header: "off", bypass: true });
  const privateText = "no-log".repeat(170);
  await chat(first, [{ role: "user", content: privateText }], false, {
    headers: { "x-omniroute-no-log": "yes" },
    noLog: true,
  });
  assert.equal((await call(first, "inspect", { hash: hash(privateText) })).found, false);
  const boundary = "x".repeat(199) + "🎉" + "y".repeat(430);
  await chat(second, [{ role: "user", content: boundary }], true);
  const pipeline = [{ engine: "ccr", config: { minChars: 1200 } }, { engine: "rtk" }];
  await send("/api/context/combos", { name: "ccr-test", pipeline });
  await chat(second, messages, false, { header: "ccr-test", pipeline });
  await chat(second, [{ role: "user", content: text.repeat(2) }], true, {
    header: "ccr-test",
    pipeline,
  });
  await chat(undefined, messages, true);
  assert.deepEqual(await send("/api/compression/retrieve", ref), { found: true, block: text });
  await call(first, "retrieve", { ...ref, mode: "head", n: 2 });
  await call(first, "retrieve", { ...ref, mode: "stats" });
  await call(first, "list", { offset: 0, limit: 1 });
  await call(first, "stats");
  const saved = await call(first, "store", {
    content: "one\ntwo\ntwo\n",
    contentType: "text/markdown",
    ttlSeconds: 120,
  });
  const stored = { hash: saved.reference.hash };
  await call(first, "retrieve", { ...stored, mode: "grep", pattern: "two", unique: true });
  await call(first, "list", { offset: 1 });
  assert.equal((await call(second, "delete", stored)).deleted, false);
  await call(first, "delete", stored);
  await flushCcrDurableWrites();
  await call(first, "retrieve", stored);
  const big = await call(first, "store", { content: "a\n" + "b".repeat(530000) });
  await call(first, "retrieve", { hash: big.reference.hash });
  await call(first, "retrieve", { hash: big.reference.hash, mode: "head", n: 1 });
  await call(first, "stats");
  await settings({ engines: { ccr: { enabled: false }, rtk: { enabled: true } } });
  await chat(second, messages, false, { bypass: true });

  const { getDbInstance } = await import("../../src/lib/db/core.ts");
  const tsAudit = getDbInstance()
    .prepare(
      "SELECT tool_name AS toolName, success, error_code AS errorCode FROM mcp_tool_audit ORDER BY id DESC LIMIT ?"
    )
    .all(calls);
  assert.equal(tsAudit.length, calls);
  const audit = await (
    await fetch(base + "/api/mcp/audit?limit=" + calls, { headers: { cookie } })
  ).json();
  assert.deepEqual(
    audit.entries.map(({ toolName, success, errorCode }) => ({
      toolName,
      success: Number(success),
      errorCode: errorCode ?? null,
    })),
    tsAudit.map((row) => ({ ...row }))
  );
  for (const row of audit.entries) assert([first.id, second.id].includes(row.apiKeyId));
  const { closeAuditDb } = await import("../../open-sse/mcp-server/audit.ts");
  closeAuditDb();
  console.log(roundTrips + " CCR chat requests and " + calls + " paired MCP operations passed");
  return async function verifyRestart(origin) {
    base = origin;
    const read = async (key, hash) => {
      const result = await rpc(key, "tools/call", tool("retrieve", { hash }));
      assert.equal(result.result.isError, false);
      return JSON.parse(result.result.content[0].text);
    };
    for (const deleted of [true, false]) {
      const response = await rpc(second, "tools/call", tool("delete", ref));
      assert.deepEqual(JSON.parse(response.result.content[0].text), { deleted });
    }
    assert.equal((await read(second, ref.hash)).found, false);
    assert.equal((await read(first, ref.hash)).content, text);
    assert.equal((await read(reader, ref.hash)).found, false);
    assert.equal((await read(first, stored.hash)).found, false);
    assert.equal((await read(first, big.reference.hash)).found, false);
    assert.equal((await read(first, hash(privateText))).found, false);
    console.log("CCR restart verified owner, isolation, deletion, memory-only and no-log blocks");
  };
}
