import { fixture } from "./rust-rtk-structural.mjs";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { applyRtkCompression } from "../../open-sse/services/compression/engines/rtk/index.ts";
import {
  applyCompression,
  selectCompressionPlan,
} from "../../open-sse/services/compression/strategySelector.ts";

export async function chatChecks(base, cookie) {
  const sent = [];
  const hold = {};
  const provider = createServer(async (req, res) => {
    let body = "";
    for await (const chunk of req) body += chunk;
    const payload = JSON.parse(body);
    sent.push(payload);
    if (payload.stream) {
      res.writeHead(200, { "content-type": "text/event-stream" });
      const chunk = {
        id: "chatcmpl-local",
        object: "chat.completion.chunk",
        model: payload.model,
        choices: [{ index: 0, delta: { content: "stream-ok" }, finish_reason: null }],
      };
      res.write("data: " + JSON.stringify(chunk) + "\n\n");
      if (payload.messages?.at(-1)?.content === "hold SSE") {
        await new Promise((resolve) => {
          hold.release = resolve;
          res.once("close", resolve);
        });
      }
      res.end("data: [DONE]\n\n");
      return;
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        id: "chatcmpl-local",
        model: payload.model,
        object: "chat.completion",
        choices: [
          { index: 0, message: { role: "assistant", content: "ok" }, finish_reason: "stop" },
        ],
        usage: { prompt_tokens: 20, completion_tokens: 1, total_tokens: 21 },
      })
    );
  });
  provider.listen(0, "127.0.0.1");
  await once(provider, "listening");
  let checks = 0;
  try {
    async function send(path, body, method = "POST", header) {
      const headers = { cookie, "content-type": "application/json" };
      if (header) headers["x-omniroute-compression"] = header;
      const res = await fetch(base + path, { method, headers, body: JSON.stringify(body) });
      const text = await res.text();
      assert(res.ok, path + " " + res.status + " " + text.slice(0, 250));
      return JSON.parse(text);
    }
    const { node } = await send("/api/provider-nodes", {
      name: "RTK fixture",
      prefix: "localrtk",
      apiType: "chat",
      baseUrl: "http://127.0.0.1:" + provider.address().port + "/v1",
    });
    const { connection } = await send("/api/providers", {
      provider: node.id,
      name: "test",
      apiKey: "loopback-fixture",
    });
    // This isolated fixture exceeds a minute of default provider allowance.
    // Exercise the dashboard switch while a limiter already exists, then
    // leave automatic pacing off for the remaining transcript checks.
    const status = async (origin = base) => {
      const response = await fetch(origin + "/api/rate-limits", { headers: { cookie } });
      assert.equal(response.status, 200);
      return (await response.json()).connections.find((row) => row.connectionId === connection.id);
    };
    const automatic = async (enabled) => {
      await send(
        "/api/resilience",
        { requestQueue: { autoEnableApiKeyProviders: enabled } },
        "PATCH"
      );
      assert.equal((await status()).enabled, enabled, "automatic pacing " + enabled);
    };
    const probe = (content) =>
      send("/v1/chat/completions", {
        model: "localrtk/demo",
        messages: [{ role: "user", content }],
      });
    await probe("initial pace check");
    assert.equal((await status()).active, true);
    await automatic(false);
    await probe("unpaced check");
    assert.equal((await status()).active, false);
    await automatic(true);
    await probe("paced again");
    assert.equal((await status()).active, true);
    await automatic(false);
    console.log("Live automatic pacing settings passed");
    const settings = (patch) => send("/api/settings/compression", patch, "PUT");
    const config = { customFiltersEnabled: false, enabled: true, intensity: "standard" };
    const text =
      "On branch main\nChanges not staged for commit:\n" +
      '  (use "git add" to update)\n'.repeat(12) +
      "  modified: src/lib.rs\n";
    const result = (name = "bash", content = text, command = "git status") => [
      { role: "user", content: "what changed?" },
      {
        role: "assistant",
        content: null,
        tool_calls: [
          {
            id: "tool-1",
            type: "function",
            function: { name, arguments: JSON.stringify({ command }) },
          },
        ],
      },
      { role: "tool", tool_call_id: "tool-1", content },
    ];
    let effective;
    async function compare(messages, header, changed, options = config, structural = false) {
      const request = { model: "localrtk/demo", messages };
      const before = sent.length;
      const ts = applyRtkCompression(request, {
        config: options,
        rtkStructuralRenderersEnabled: structural,
      });
      if (structural) assert.equal(ts.compressed, changed, "TS structural chat #" + (checks + 1));
      if (changed) assert(ts.compressed, "TS fixture did not compress");
      await send("/v1/chat/completions", request, "POST", header);
      assert.equal(sent.length, before + 1);
      const payload = sent.at(-1);
      const expected = changed ? ts.body.messages : messages;
      assert.deepEqual(
        payload.messages.map((m) => m.content),
        expected.map((m) => m.content),
        "chat #" + (checks + 1) + " " + header
      );
      assert.equal(payload.messages.at(-1).tool_call_id, expected.at(-1).tool_call_id);
      checks++;
    }
    const toggle = { rtk: { enabled: true, level: "standard" } };
    await settings({ enabled: false, engines: toggle, rtkConfig: config });
    await compare(result(), "engine:rtk", false);
    effective = await settings({ enabled: true, engines: toggle });
    for (const header of [undefined, "off", "safe", "default", "engine:rtk", "allow-lossy"]) {
      const plan = selectCompressionPlan(
        effective,
        null,
        200,
        { messages: result() },
        undefined,
        {},
        header ?? null
      );
      const chosen =
        plan.mode === "rtk" || plan.stackedPipeline?.some((s) => s.engine === "rtk") === true;
      assert.equal(chosen, ["engine:rtk", "allow-lossy"].includes(header), "TS plan " + header);
      await compare(result(), header, chosen);
    }
    const streaming = { model: "localrtk/demo", messages: result(), stream: true };
    const stream = await fetch(base + "/v1/chat/completions", {
      method: "POST",
      headers: {
        cookie,
        "content-type": "application/json",
        "x-omniroute-compression": "engine:rtk",
      },
      body: JSON.stringify(streaming),
    });
    assert.equal(stream.status, 200);
    assert.match(stream.headers.get("content-type"), /^text\/event-stream/);
    const events = await stream.text();
    assert.match(events, /stream-ok/);
    assert.match(events, /data: \[DONE\]/);
    const streamed = applyRtkCompression(streaming, { config });
    assert(streamed.compressed);
    assert.equal(sent.at(-1).messages.at(-1).content, streamed.body.messages.at(-1).content);
    assert.equal(sent.at(-1).stream, true);
    checks++;
    const responses = {
      model: "localrtk/demo",
      input: [
        { type: "message", role: "user", content: "check" },
        { type: "function_call", name: "bash", call_id: "c1", arguments: "{}" },
        { type: "function_call_output", call_id: "c1", output: text },
      ],
    };
    const adapted = applyRtkCompression(responses, { config });
    assert(adapted.compressed);
    await send("/v1/responses", responses, "POST", "engine:rtk");
    assert.equal(sent.at(-1).messages.at(-1).tool_call_id, "c1");
    assert.equal(sent.at(-1).messages.at(-1).content, adapted.body.input.at(-1).output);
    checks++;
    await compare(result("read_file"), "engine:rtk", false);
    await compare(result("exec", [{ type: "text", text }]), "engine:rtk", true);
    await compare(result("terminal", "tiny"), "engine:rtk", false);
    const anthropic = [
      {
        role: "assistant",
        content: [{ type: "tool_use", id: "test", name: "bash", input: { cmd: "git status" } }],
      },
      {
        role: "user",
        content: [
          { type: "text", text: "untouched" },
          { type: "tool_result", tool_use_id: "test", content: text },
          { type: "tool_result", tool_use_id: "test", is_error: true, content: text },
          {
            type: "tool_result",
            tool_use_id: "test",
            content: [
              { type: "text", text, cache_control: { type: "ephemeral" } },
              { type: "text", text },
            ],
          },
        ],
      },
    ];
    await compare(anthropic, "engine:rtk", true);
    const enabled = { ...config, enableRenderers: true };
    const flag = (value) =>
      send(
        "/api/settings/feature-flags",
        { key: "OMNIROUTE_RTK_STRUCTURAL_RENDERERS_ENABLED", value: String(value) },
        "PUT"
      );
    await flag(true);
    await settings({ rtkConfig: enabled });
    for (const [tool, file, command, changed] of [
      ["Glob", "listing-glob.txt", undefined, true],
      ["glob_file_search", "listing-glob-found.txt", undefined, true],
      ["Grep", "rg-n-interleaved.txt", undefined, true],
      ["Read", "listing-glob.txt", undefined, false],
      ["bash", "diff-multi-file.diff", "git diff", true],
      ["terminal", "diff-mixed-binary.diff", "git diff", false],
      ["exec", "test-pytest-green.txt", "pytest", true],
    ])
      await compare(
        result(tool, await fixture(file), command),
        "engine:rtk",
        changed,
        enabled,
        true
      );
    const { GET: monitor } = await import("../../src/app/api/monitoring/compression/route.ts");
    const path = "/api/monitoring/compression";
    assert.equal((await fetch(base + path)).status, 401);
    async function snapshot(hits, misses) {
      const rust = await fetch(base + path, { headers: { cookie } });
      const ts = await monitor();
      assert.equal(rust.status, 200);
      assert.equal(rust.headers.get("cache-control"), ts.headers.get("cache-control"));
      const actual = await rust.json(),
        expected = await ts.json();
      assert.equal(new Date(actual.timestamp).toISOString(), actual.timestamp);
      assert.deepEqual(actual.compression, expected.compression);
      assert.equal(actual.compression.memo.hits, hits);
      assert.equal(actual.compression.memo.misses, misses);
    }
    await snapshot(0, 0);
    const first = await send("/api/keys", { name: "Memo A" });
    const second = await send("/api/keys", { name: "Memo B" });
    const privateKey = await send("/api/keys", { name: "Private", noLog: true });
    let configuration = await settings({ memoizeCompressionResults: true });
    const request = {
      model: "localrtk/demo",
      messages: result("bash", await fixture("diff-multi-file.diff"), "git diff"),
    };
    async function checkMemo(key, structural = true, noLog = false) {
      const oracle = applyCompression(request, "rtk", {
        config:
          noLog || key?.noLog
            ? { ...configuration, memoizeCompressionResults: false }
            : configuration,
        principalId: key?.id,
        rtkStructuralRenderersEnabled: structural,
      });
      const response = await fetch(base + "/v1/chat/completions", {
        method: "POST",
        headers: {
          "x-omniroute-compression": "engine:rtk",
          "content-type": "application/json",
          ...(noLog ? { "x-omniroute-no-log": "yes" } : {}),
          ...(key ? { authorization: "Bearer " + key.key } : { cookie }),
        },
        body: JSON.stringify(request),
      });
      assert.equal(response.status, 200, (await response.text()).slice(0, 100));
      assert.equal(sent.at(-1).messages.at(-1).content, oracle.body.messages.at(-1).content);
      checks++;
    }
    await checkMemo();
    await checkMemo({ ...privateKey, noLog: true });
    await checkMemo(first, true, true);
    await snapshot(0, 0);
    await checkMemo(first);
    await checkMemo(first);
    await checkMemo(second);
    await snapshot(1, 2);
    await flag(false);
    await checkMemo(first, false);
    await snapshot(1, 3);
    configuration = await settings({ rtkConfig: { ...enabled, maxCharsPerResult: 150 } });
    await checkMemo(first, false);
    await snapshot(1, 4);
    configuration = await settings({ cacheMinutes: configuration.cacheMinutes === 4 ? 5 : 4 });
    await checkMemo(first, false);
    await snapshot(1, 5);
    configuration = await settings({ memoizeCompressionResults: false, rtkConfig: config });
    await checkMemo(first, false);
    await snapshot(1, 5);
    const { conversationChat } = await import("./rust-conversations.mjs");
    const verifyConversations = await conversationChat({ base, cookie, send, hold });
    const { checkCcrChat } = await import("./rust-ccr-chat.mjs");
    const verifyRestart = await checkCcrChat({ base, cookie, send, settings, sent });
    await settings({ exclusions: ["de*"] });
    await compare(result(), "engine:rtk", false);
    await settings({ exclusions: [], engines: { rtk: { enabled: false } } });
    await compare(result(), "engine:rtk", false);
    console.log(checks + " RTK requests verified at loopback provider");
    return async (origin) => {
      assert.equal((await status(origin)).enabled, false, "automatic pacing after restart");
      await verifyConversations(origin);
      await verifyRestart(origin);
    };
  } finally {
    provider.close();
    provider.closeAllConnections();
  }
}
