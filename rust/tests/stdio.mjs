import { spawn } from "node:child_process";
import { strict as assert } from "node:assert";
import { once } from "node:events";
import { createInterface } from "node:readline";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
export async function check({ data, request }) {
  const transport = (enabled) =>
    request("/api/settings", { mcpTransport: "stdio", mcpEnabled: enabled }, true, "PATCH");
  await transport(true);
  const child = spawn("target/debug/omniroute", ["--mcp-stdio"], {
    stdio: ["pipe", "pipe", "inherit"],
    env: {
      ARENA_ELO_SYNC_ENABLED: "false",
      OPENROUTER_PROVIDER_STATS_ENABLED: "false",
      DATA_DIR: data,
      HOME: data,
      PATH: "",
      OMNIROUTE_API_KEY: "stdio-fixture-key",
      OMNIROUTE_MCP_SCOPES:
        "read:health,read:combos,read:usage,read:models,read:quota,read:cache,read:skills,read:compression,write:compression",
    },
  });
  const exit = once(child, "exit");
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const deadline = setTimeout(() => child.kill("SIGKILL"), 15000);
  async function send(v) {
    child.stdin.write(
      (typeof v === "string" ? v : JSON.stringify({ jsonrpc: "2.0", ...v })) + "\n"
    );
    const line = await lines.next();
    assert.equal(line.done, false);
    return JSON.parse(line.value);
  }
  try {
    assert.equal((await send("{")).error.code, -32700);
    const init = await send({
      id: 0,
      method: "initialize",
      params: { protocolVersion: "2025-03-26" },
    });
    assert.equal(init.result.protocolVersion, "2025-03-26");
    child.stdin.write(
      JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n"
    );
    const { tools } = (await send({ id: 1, method: "tools/list" })).result;
    const status = await request("/api/mcp/status");
    assert.equal(status.online, true);
    assert.equal(status.heartbeatPath, join(data, "runtime", "mcp-heartbeat.json"));
    assert.equal(status.heartbeat.pid, child.pid);
    assert.equal(status.heartbeat.toolCount, tools.length);
    assert.equal(status.heartbeat.pidAlive, true);
    assert.equal(status.httpTransport.online, false);
    assert.ok(tools.length >= 8);
    assert.ok(!tools.some((t) => t.name === "omniroute_cache_flush"));
    const denied = await send({
      id: 3,
      method: "tools/call",
      params: { name: "omniroute_cache_flush", _meta: { scopes: ["*"] }, arguments: {} },
    });
    assert.equal(denied.error.code, -32003);
    for (const { name, inputSchema } of tools) {
      if (inputSchema.required?.length) continue;
      const out = await send({
        id: name,
        method: "tools/call",
        params: { name, arguments: name === "omniroute_cost_report" ? { period: "day" } : {} },
      });
      assert.equal(out.id, name);
      assert.equal(out.result?.isError, false, JSON.stringify(out.error));
      const payload = JSON.parse(out.result.content[0].text);
      if (name === "omniroute_cost_report")
        assert.equal(payload.requestCount, (await request("/api/usage/history")).totalRequests);
      if (name === "omniroute_cache_stats")
        assert.deepEqual(payload.semanticCache, (await request("/api/cache")).semanticCache);
      if (name === "omniroute_check_quota") assert.ok(payload.providers.length > 0);
    }
    const ccr = async (name, args) => {
      const response = await send({
        id: name,
        method: "tools/call",
        params: { name: "omniroute_ccr_" + name, arguments: args },
      });
      assert.equal(response.result?.isError, false, JSON.stringify(response.error));
      return JSON.parse(response.result.content[0].text);
    };
    const content = "local stdio CCR fixture";
    const {
      reference: { hash },
    } = await ccr("store", { content });
    assert.equal((await ccr("retrieve", { hash })).content, content);
    assert.deepEqual(await request("/api/compression/retrieve", { hash }), { found: false });
    assert.equal((await ccr("delete", { hash })).deleted, true);
    const invalid = await send({
      id: 2,
      method: "tools/call",
      params: { name: "omniroute_cost_report", arguments: { period: "bad" } },
    });
    assert.equal(invalid.error.code, -32602);
    assert.equal(
      (await request("/api/mcp/audit?success=false")).entries[0].toolName,
      "omniroute_cost_report"
    );
    await transport(false);
    // Keep stdin open to ensure a settings change stops even an idle server.
    assert.equal((await exit)[0], 0);
    const offline = await request("/api/mcp/status");
    assert.equal(offline.online, false);
    assert.equal(offline.heartbeat.pidAlive, false);
    await transport(true);
    console.log("MCP stdio, permission checks, heartbeat and idle shutdown passed");
  } finally {
    clearTimeout(deadline);
    if (child.exitCode === null) child.kill("SIGTERM");
    await exit;
  }
}
