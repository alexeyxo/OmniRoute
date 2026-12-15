// Exercise the Rust router's recovery on loopback. The normal echo server is the
// reserve. Only the disposable primary is disconnected or returns errors.
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";

export async function recovery({ base, cookie, post, echo, echoCount, includeTimeout = false }) {
  let fault = "healthy",
    primaryCalls = 0,
    serial = 0;
  let pending;
  const server = createServer(async (req, res) => {
    if (req.url !== "/v1/chat/completions") return echo(req, res);
    primaryCalls++;
    if (fault === "healthy") return echo(req, res);
    req.resume();
    if (fault === "timeout" || fault === "cancel" || fault === "cancel-sse") {
      const active = pending;
      res.once("close", () => active.closed.resolve());
      if (fault === "cancel-sse") {
        res.writeHead(200, { "content-type": "text/event-stream" });
        res.write('data: {"choices":[{"index":0,"delta":{"content":"partial"}}]}\n\n');
      }
      if (fault === "cancel") active.started.resolve();
      return;
    }
    if (fault === "stream") {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write('data: {"choices":[{"index":0,"delta":{"content":"partial"}}]}\n\n');
      await delay(100);
      res.destroy();
      return;
    }
    if (fault === 429) res.setHeader("retry-after", "2");
    res.writeHead(fault, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: { message: "Synthetic outage" } }));
  });
  async function start(port) {
    server.listen(port, "127.0.0.1");
    await once(server, "listening");
  }
  async function stop() {
    const closed = once(server, "close");
    server.close();
    server.closeAllConnections();
    await closed;
  }
  const model = "primary/synthetic";
  const combo = "readiness-fallback";
  async function request(target = combo, stream = false, signal) {
    const id = "recovery-" + ++serial;
    const before = primaryCalls;
    const echoes = echoCount();
    const response = await fetch(base + "/v1/chat/completions", {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      signal: signal || AbortSignal.timeout(fault === "timeout" ? 145000 : 5000),
      redirect: "error",
      body: JSON.stringify({ model: target, stream, messages: [{ role: "user", content: id }] }),
    });
    let text = "",
      aborted = false;
    try {
      for await (const chunk of response.body.pipeThrough(new TextDecoderStream())) {
        text += chunk;
        if (fault === "cancel-sse" && text.includes("partial")) pending.started.resolve();
      }
    } catch (error) {
      if (fault !== "stream" || error.name !== "TypeError") throw error;
      aborted = true;
    }
    const status = response.status;
    if (status === 200 && fault !== "stream") {
      if (stream) {
        const data = text
          .split(/\r?\n/)
          .filter((s) => s.startsWith("data:"))
          .map((s) => s.slice(5).trim());
        assert.equal(data.pop(), "[DONE]");
        assert.equal(
          data.map((s) => JSON.parse(s).choices?.[0]?.delta?.content ?? "").join(""),
          "ok-" + id
        );
      } else assert.equal(JSON.parse(text).choices[0].message.content, "ok-" + id);
    }
    return { status, text, aborted, calls: primaryCalls - before, echoes: echoCount() - echoes };
  }
  async function verify(calls, stream = false) {
    const result = await request(combo, stream);
    assert.equal(result.status, 200, result.text);
    assert.equal(result.echoes, 1, "Expected one successful provider call");
    assert.equal(result.calls, calls, "Unexpected primary request count");
  }
  async function cancel(stream) {
    fault = stream ? "cancel-sse" : "cancel";
    pending = { started: Promise.withResolvers(), closed: Promise.withResolvers() };
    const aborted = new AbortController();
    const calls = primaryCalls,
      echoes = echoCount();
    const deadline = AbortSignal.timeout(5000);
    const result = request(combo, stream, AbortSignal.any([aborted.signal, deadline]));
    const failure = result.catch((error) => error);
    await Promise.race([
      pending.started.promise,
      failure.then((error) => {
        throw error;
      }),
    ]);
    aborted.abort();
    assert.equal((await failure).name, "AbortError");
    await Promise.race([
      pending.closed.promise,
      once(deadline, "abort").then(() => {
        throw new Error("Upstream connection survived client cancellation");
      }),
    ]);
    assert.equal(primaryCalls, calls + 1);
    assert.equal(echoCount(), echoes, "Cancellation replayed a request on the reserve");
    fault = "healthy";
    await verify(1, stream);
  }
  const report = {};
  try {
    await start(0);
    const { port } = server.address();
    const { node } = await post("/api/provider-nodes", {
      name: "Primary",
      prefix: "primary",
      apiType: "chat",
      baseUrl: "http://127.0.0.1:" + port + "/v1",
    });
    const { connection } = await post("/api/providers", {
      provider: node.id,
      name: "Primary",
      apiKey: "test-only",
    });
    await post("/api/combos", {
      name: combo,
      models: [model, "bench/synthetic"],
      strategy: "priority",
    });
    await verify(1);
    await stop();
    const offline = await request(model);
    assert.equal(offline.status, 502);
    assert.equal(offline.echoes, 0);
    await verify(0);
    await verify(0, true);
    await start(port);
    await verify(1);
    report.offline = { direct: offline.status, fallback: ["chat", "sse"], resumed: true };
    console.log("Offline, failover and restart passed");

    fault = "stream";
    const cut = await request(combo, true);
    assert.equal(cut.status, 200);
    assert.match(cut.text, /partial/);
    assert.doesNotMatch(cut.text, /\[DONE\]/);
    assert.equal(cut.echoes, 0, "Partial stream must not be silently restarted");
    assert.ok(cut.aborted || cut.text.includes("error"));
    fault = "healthy";
    await verify(1, true);
    report.interruptedStream = { aborted: cut.aborted, resumed: true };
    console.log("Partial SSE and new stream passed");

    await post("/api/rate-limits", { connectionId: connection.id, enabled: true });
    // Start late in a second to catch a cooldown rounded down to whole seconds.
    await delay(400);
    await delay((1600 - (Date.now() % 1000)) % 1000);
    fault = 429;
    const limited = await request(model);
    assert.equal(limited.status, 429);
    assert.equal(limited.calls, 1);
    fault = "healthy";
    const since = performance.now();
    await verify(0);
    await delay(1650);
    assert(performance.now() - since < 1950, "Missed the pre-expiry probe");
    const stillLimitedMs = Math.round(performance.now() - since);
    await verify(0);
    await delay(500);
    await verify(1);
    report.rateLimit = {
      retryAfterSeconds: 2,
      stillLimitedMs,
      confirmedAfterMs: Math.round(performance.now() - since),
    };
    console.log("Rate-limit fallback and recovery passed");

    await post("/api/rate-limits", { connectionId: connection.id, enabled: false });
    await cancel(false);
    await cancel(true);
    report.cancelled = ["before-headers", "during-sse"];
    console.log("Client cancellation closed both upstream requests without replay");
    for (const code of [500, 429]) {
      fault = code;
      await verify(1);
      fault = "healthy";
      await verify(1);
    }
    report.fallback = [500, 429];
    console.log("Same-request fallback after HTTP 500 and 429 passed");
    if (includeTimeout) {
      fault = "timeout";
      pending = { started: Promise.withResolvers(), closed: Promise.withResolvers() };
      const start = performance.now();
      console.log("Waiting for the native 120-second read timeout");
      await verify(1);
      const elapsedMs = Math.round(performance.now() - start);
      assert(elapsedMs >= 119000 && elapsedMs < 145000, "Unexpected read timeout");
      await Promise.race([
        pending.closed.promise,
        delay(3000, null, { ref: false }).then(() => {
          throw new Error("Timed out provider still connected");
        }),
      ]);
      fault = "healthy";
      await verify(1);
      report.timeout = { elapsedMs, fallback: true, resumed: true };
      console.log("Read timeout fallback and recovery passed", elapsedMs);
    }
    fault = 503;
    for (let i = 0; i < 12; i++) {
      if (i === 11) await delay((1600 - (Date.now() % 1000)) % 1000);
      await verify(1, i % 2 === 1);
    }
    const opened = performance.now();
    fault = "healthy";
    await verify(0);
    await verify(0, true);
    console.log("Breaker opened after 12 failures");
    await delay(29500);
    const stillOpenMs = Math.round(performance.now() - opened);
    assert(stillOpenMs < 29950, "Missed the pre-expiry breaker probe");
    await verify(0);
    await delay(650);
    await verify(1);
    await verify(1, true);
    report.breaker = {
      failures: 12,
      stillOpenMs,
      confirmedAfterMs: Math.round(performance.now() - opened),
    };
    return report;
  } finally {
    if (server.listening) await stop();
  }
}
