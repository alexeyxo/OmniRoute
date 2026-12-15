// Run the same HTTP contract against isolated production servers, one at a time.
import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";
import { accessSync } from "node:fs";
import { firstText, pauseMs } from "./first-text.mjs";
import { largestTables, leakCheck, monitor, snapshot } from "./resources.mjs";
import { seedHistory, verifyHistory } from "./retention.mjs";
import { recovery } from "./recovery.mjs";
import { clientReport } from "./client-report.mjs";
import { overnightPlan, runOvernight, verifyAccounting } from "./overnight.mjs";

const overnight = overnightPlan(process.argv.slice(2));
const chatOnly = process.argv[2] === "chat";
const fixed = process.argv[2] === "fixed-rate";
const concurrency = fixed || process.argv[2] === "concurrency";
const binary = resolve(
  process.env.RUST_BINARY || "target/release/omniroute"
);
const server = process.env.TS_REFERENCE_SERVER && resolve(process.env.TS_REFERENCE_SERVER);
const random = () => randomBytes(32).toString("hex");
const password = random();
const suite = process.argv[2] || "load";
const reverse = suite === "capacity-reverse";
const mode =
  suite === "recovery-timeout"
    ? "recovery"
    : reverse
      ? "capacity"
      : suite === "paired"
        ? "load"
        : suite;
const clientsRun = suite === "clients" || suite === "clients-pilot";
const bursts = suite === "clients-pilot" ? 3 : 30;
const measured = ["pilot", "endurance", "capacity", "retention"].includes(mode);
const rustOnly = !!overnight || concurrency || measured || chatOnly || mode === "recovery";
assert(rustOnly || clientsRun || ["smoke", "load", "stress", "soak", "first-text"].includes(mode));
const levels = suite === "clients-pilot" ? [8] : [1, 8, 32, 64, 128];
const rounds = clientsRun ? levels.length : ["paired", "first-text"].includes(suite) ? 3 : 1;
const results = [];
let hits = 0,
  chatHits = 0,
  wrong = 0;
async function echo(req, res) {
  if (req.url === "/v1/models") {
    res.writeHead(200, { "Content-Type": "application/json" });
    return res.end(
      JSON.stringify({
        object: "list",
        data: [{ id: "synthetic", object: "model", owned_by: "bench" }],
      })
    );
  }
  if (req.url !== "/v1/chat/completions" || req.method !== "POST") {
    res.writeHead(404);
    return res.end();
  }
  let raw = "";
  for await (const chunk of req) raw += chunk;
  const { model, messages, stream } = JSON.parse(raw);
  if (model !== "synthetic" || req.headers.authorization !== "Bearer test-only") wrong++;
  hits++;
  if (!messages?.length) {
    wrong++;
    res.writeHead(400);
    return res.end();
  }
  const last = messages.at(-1).content;
  const prompt = Array.isArray(last) ? last.map((c) => c.text).join("") : last;
  const content = "ok-" + prompt;
  const meta = { id: "chatcmpl-1", created: 1700000000, model };
  const usage = { prompt_tokens: 8, completion_tokens: 2, total_tokens: 10 };
  if (!stream) {
    chatHits++;
    res.writeHead(200, { "Content-Type": "application/json" });
    return res.end(
      JSON.stringify({
        ...meta,
        object: "chat.completion",
        choices: [{ index: 0, message: { role: "assistant", content }, finish_reason: "stop" }],
        usage,
      })
    );
  }
  res.writeHead(200, { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" });
  for (const [i, delta] of [
    { role: "assistant", content: "ok-" },
    { content: content.slice(3) },
    {},
  ].entries()) {
    res.write(
      "data: " +
        JSON.stringify({
          ...meta,
          object: "chat.completion.chunk",
          choices: [{ index: 0, delta, finish_reason: i === 2 ? "stop" : null }],
          ...(i === 2 ? { usage } : {}),
        }) +
        "\n\n"
    );
    if (i === 0 && mode === "first-text") await delay(pauseMs);
  }
  res.end("data: [DONE]\n\n");
}
const mock = createServer(echo);
async function listen(server) {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server.address().port;
}
const upstream = await listen(mock);
async function bench(name, trial) {
  const tmp = await realpath(await mkdtemp(join(tmpdir(), "omni-perf-")));
  const probe = createServer();
  const port = await listen(probe);
  await new Promise((done) => probe.close(done));
  const base = "http://127.0.0.1:" + port;
  const env = {
    PATH: process.env.PATH,
    HOME: tmp,
    TMPDIR: tmp,
    API_HOST: "127.0.0.1",
    DATA_DIR: join(tmp, "data"),
    API_PORT: String(port),
    PORT: String(port),
    HOSTNAME: "127.0.0.1",
    INITIAL_PASSWORD: password,
    JWT_SECRET: random(),
    STORAGE_ENCRYPTION_KEY: random(),
    REQUIRE_API_KEY: "false",
    NEXT_TELEMETRY_DISABLED: "1",
    // Keep background catalog traffic out of the loopback benchmark.
    ARENA_ELO_SYNC_ENABLED: "false",
    OPENROUTER_PROVIDER_STATS_ENABLED: "false",
    DISABLE_SQLITE_AUTO_BACKUP: "true",
    NODE_ENV: "production",
  };
  if (concurrency) {
    for (const key of [
      "OMNIROUTE_SQLITE_PROFILE",
      "OMNIROUTE_SQLITE_MEMSTATUS",
      "OMNIROUTE_SQLITE_READERS",
      "OMNIROUTE_SQLITE_BATCH_SIZE",
    ])
      if (process.env[key]) env[key] = process.env[key];
  }
  // Avoid expiring cache rows during the accounting check.
  if (overnight) env.SEMANTIC_CACHE_TTL_MS = String(12 * 3600 * 1000);
  const ts = name === "ts";
  const controller = new AbortController();
  const { signal } = controller;
  function interrupt() {
    controller.abort();
  }
  if (overnight) {
    process.on("SIGINT", interrupt);
    process.on("SIGTERM", interrupt);
  }
  let child, done;
  async function launch() {
    signal.throwIfAborted();
    child = spawn(ts ? process.execPath : binary, ts ? [server] : ["--server"], {
      cwd: tmp,
      env,
      stdio: process.env.BENCH_DEBUG ? "inherit" : "ignore",
    });
    if ((concurrency || overnight) && process.env.BENCH_DEBUG) console.log("Router PID", child.pid);
    done = once(child, "exit");
    let ready = false;
    for (let i = 0; i < 120; i++) {
      signal.throwIfAborted();
      if (child.exitCode !== null || child.signalCode) break;
      const r = await fetch(base + "/api/settings/require-login", {
        signal: AbortSignal.timeout(3000),
      }).catch(() => null);
      if (r?.ok) {
        ready = true;
        break;
      }
      await delay(150);
    }
    assert(ready, name + " not ready");
  }
  try {
    await launch();
    let cookie = "";

    async function post(path, data, method = "POST") {
      const r = await fetch(base + path, {
        method,
        headers: { cookie, "content-type": "application/json" },
        body: JSON.stringify(data),
      });
      if (!r.ok)
        throw Error(name + " " + path + " " + r.status + " " + (await r.text()).slice(0, 180));

      if (!cookie) cookie = r.headers.get("set-cookie").split(";")[0];
      assert.equal(r.headers.get("x-omniroute-backend") === "rust", !ts);
      return r.json();
    }
    await post("/api/auth/login", { password });
    const { node } = await post("/api/provider-nodes", {
      name: "Bench",
      prefix: "bench",
      apiType: "chat",
      baseUrl: "http://127.0.0.1:" + upstream + "/v1",
    });
    const { connection } = await post("/api/providers", {
      provider: node.id,
      name: "Mock",
      apiKey: "test-only",
    });
    let billingKey;
    if (overnight) {
      await post("/api/pricing", { bench: { synthetic: { input: 3, output: 13 } } }, "PATCH");
      ({ key: billingKey } = await post("/api/keys", { name: "overnight-fixture" }));
      assert(billingKey, "Missing synthetic API key");
    }
    async function profile(scenario, clients, phase, window) {
      const result = join(tmp, "metrics.json");
      await rm(result, { force: true });
      const before = hits;
      const start =
        window || phase === "clients" ? await snapshot(child.pid, tmp, !!overnight) : null;
      signal.throwIfAborted();
      const runner = spawn(
        process.env.K6_BIN || "k6",
        [
          "run",
          "--quiet",
          "--no-usage-report",
          phase === "clients" ? "benchmarks/k6/clients.js" : "benchmarks/k6/compare.js",
        ],
        {
          env: {
            PATH: process.env.PATH,
            HOME: tmp,
            MODE: phase === "warmup" ? "smoke" : phase === "clients" ? "load" : phase,
            ROUNDS: String(bursts),
            PHASE: overnight ? random() : random().slice(0, 8),
            COUNT: String(clients * 3),
            CLIENTS: String(clients),
            BASE: base,
            COOKIE: cookie,
            ...(billingKey && { BILLING_KEY: billingKey }),
            CASE: scenario,
            RESULT: result,
          },
          stdio: "inherit",
        }
      );
      const cancel = () => runner.kill();
      signal.addEventListener("abort", cancel, { once: true });
      let resources;
      try {
        if (start)
          resources = await monitor(
            child.pid,
            tmp,
            runner,
            start,
            phase === "clients" || concurrency || mode === "overnight-pilot" ? 500 : 5000
          );
        else {
          const [exit] = await once(runner, "exit");
          assert.equal(exit, 0, name + " " + scenario + " " + clients + " " + phase);
        }
      } finally {
        signal.removeEventListener("abort", cancel);
      }
      signal.throwIfAborted();
      const metrics = JSON.parse(await readFile(result, "utf8"));
      const requests = metrics.http_reqs.count;
      assert(requests > 0);
      if (phase === "smoke" || phase === "warmup") assert.equal(requests, clients * 3);
      assert.equal(metrics.checks.passes, requests);
      assert.equal(metrics.checks.fails, 0);
      assert.equal(metrics.http_req_failed.rate, 0);
      assert.equal(metrics.dropped_iterations?.count ?? 0, 0);
      assert.equal(wrong, 0);
      const round = (v) => Number(v.toFixed(3));
      const operations = {};
      if (scenario === "mixed") {
        for (const key of ["chat", "sse", "settings"]) {
          const duration = metrics["latency_" + key];
          const count = metrics["requests_" + key].count;
          assert(count > 0);
          operations[key] = {
            requests: count,
            p95Ms: round(duration["p(95)"]),
            p99Ms: round(duration["p(99)"]),
          };
        }
        assert.equal(
          Object.values(operations).reduce((n, x) => n + x.requests, 0),
          requests
        );
      }
      const reads = scenario === "settings" ? requests : (operations.settings?.requests ?? 0);
      assert.equal(hits - before, requests - reads);
      const row = {
        name,
        ...(window && { window, resources, operations }),
        ...(overnight && { finished: new Date().toISOString() }),
        ...(rounds > 1 && { trial }),
        scenario,
        clients: phase === "stress" ? "1-32" : clients,
        requests,
        failed: metrics.checks.fails,
        upstream: hits - before,
        rps: round(metrics.http_reqs.rate),
        medianMs: round(metrics.verified_ms.med),
        p95Ms: round(metrics.verified_ms["p(95)"]),
        p99Ms: round(metrics.verified_ms["p(99)"]),
        dropped: metrics.dropped_iterations?.count ?? 0,
        meanBytes: round(metrics.verified_bytes.count / requests),
      };
      if (phase === "clients") {
        assert.equal(requests, clients * bursts);
        for (const stats of Object.values(operations)) assert.equal(stats.requests, requests / 3);
        row.operations = operations;
        row.resources = resources;
        row.cpuSecondsPer1k = round((resources.cpuSeconds * 1000) / requests);
        row.overruns = metrics.overruns.count;
        row.startLagP95Ms = round(metrics.start_lag_ms["p(95)"]);
        await delay(5000);
        row.idleMiB = (await snapshot(child.pid, tmp)).rssMiB;
      }
      if (phase === mode || phase === "clients" || (overnight && window)) {
        results.push(row);
        console.log(JSON.stringify(row));
      }
    }
    // Warm up once under the factory limits. Only the disposable mock connection
    // gets unrestricted throughput during the measured windows.
    await profile("chat", 1, "warmup");
    await post("/api/rate-limits", { connectionId: connection.id, enabled: false });
    const limits = await fetch(base + "/api/rate-limits", { headers: { cookie } });
    assert.equal(
      (await limits.json()).connections.find((c) => c.connectionId === connection.id)?.enabled,
      false
    );
    const verify = () => verifyAccounting(tmp, hits, chatHits);
    if (overnight) {
      await runOvernight({
        plan: overnight,
        home: tmp,
        pid: child.pid,
        hitCount: () => hits,
        windows: results,
        signal,
        profile,
        verify,
        async restart() {
          assert(child.kill("SIGKILL"), "Rust server exited before restart");
          const [, reason] = await done;
          assert.equal(reason, "SIGKILL");
          await launch();
        },
      });
      return;
    }
    if (clientsRun) {
      await profile("mixed", 8, "smoke");
      await profile("mixed", levels[trial - 1], "clients");
      return;
    }
    if (mode === "recovery") {
      const result = await recovery({
        base,
        cookie,
        post,
        echo,
        echoCount: () => hits,
        includeTimeout: suite === "recovery-timeout",
      });
      assert.equal(wrong, 0);
      results.push(result);
      console.log(JSON.stringify(result));
      return;
    }
    if (concurrency) {
      const clients = fixed ? 128 : Number(process.env.CLIENTS || 64);
      assert([1, 8, 32, 64, 128].includes(clients));
      await profile("mixed", 8, "smoke");
      await profile("mixed", clients, fixed ? "fixed-pilot" : "pilot");
      await profile("mixed", clients, mode, 1);
      Object.assign(results.at(-1), await verify());
      if (fixed) {
        const row = results.at(-1);
        // Allow a single iteration at the end boundary.
        assert(Math.abs(row.requests - 15000) <= 1, "Missed fixed-rate target");
        for (const op of Object.values(row.operations)) assert(Math.abs(op.requests - 5000) <= 1);
        row.scenario = "mixed-fixed-rate";
        row.targetRps = 1500;
      }
      return;
    }
    if (mode === "retention") {
      await seedHistory(tmp);
      for (let window = 1; window <= 3; window++) await profile("mixed", 32, mode, window);
      const maintenance = await verifyHistory(tmp, base, cookie);
      results.at(-1).maintenance = maintenance;
      console.log({ maintenance });
      return;
    }
    if (measured) {
      await profile("mixed", 8, "smoke");
      const windows =
        mode === "endurance" ? Array(30).fill(32) : mode === "capacity" ? [32, 64, 128] : [32];
      if (reverse) windows.reverse();
      for (const [i, clients] of windows.entries()) {
        await profile("mixed", clients, mode, i + 1);
      }
      await delay(mode === "pilot" ? 500 : 15000);
      const { rssMiB, sqliteMiB } = await snapshot(child.pid, tmp);
      const idle = {
        rssMiB,
        sqliteMiB,
        leaks: await leakCheck(child.pid),
        tablesMiB: await largestTables(tmp),
      };
      results.at(-1).idle = idle;
      console.log({ idle });
      return;
    }
    if (mode === "first-text") {
      for (const clients of [1, 8]) {
        await profile("sse", clients, "smoke");
        const before = hits;
        const stats = await firstText(base, cookie, clients);
        assert.equal(wrong, 0);
        assert.equal(hits - before, stats.requests);
        const row = { name, trial, clients, ...stats };
        results.push(row);
        console.log(JSON.stringify(row));
      }
      return;
    }
    if (chatOnly) {
      // A short paired Rust comparison. Keep the database for the whole trial.
      for (const [scenario, clients] of [
        ["chat", 1],
        ["chat", 8],
        ["conversation", 8],
      ]) {
        await profile(scenario, clients, "smoke");
        await profile(scenario, clients, "chat");
      }
      return;
    }
    for (const scenario of ["chat", "sse", "settings"]) {
      for (const clients of mode === "stress" ? [1] : [1, 8]) {
        if (mode !== "smoke") await profile(scenario, clients, "smoke");
        await profile(scenario, clients, mode);
      }
    }
  } finally {
    if (overnight) {
      process.off("SIGINT", interrupt);
      process.off("SIGTERM", interrupt);
    }
    if (child && child.exitCode === null && !child.signalCode) {
      child.kill();
      const timer = setTimeout(() => child.kill("SIGKILL"), 3500);
      await done;
      clearTimeout(timer);
    }
    await rm(tmp, { force: true, recursive: true });
  }
}
try {
  await mkdir("target", { recursive: true });
  if (!rustOnly && server) accessSync(server);
  accessSync(binary);
  for (let trial = 1; trial <= rounds; trial++) {
    const order = trial % 2 ? ["ts", "rust"] : ["rust", "ts"];
    for (const name of rustOnly || !server ? ["rust"] : order) await bench(name, trial);
  }
  if (clientsRun && server) await writeFile("target/perf-" + suite + ".html", clientReport(results));
  if (!overnight)
    await writeFile("target/perf-" + suite + ".json", JSON.stringify(results, null, 2) + "\n");
} finally {
  mock.closeAllConnections();
  mock.close();
}
