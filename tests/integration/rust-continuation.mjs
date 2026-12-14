import { paired as recordPair } from "./rust-evidence.mjs";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { randomBytes } from "node:crypto";
import { realpath, mkdtemp, mkdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import "tsx/esm";
import { readFileSync } from "node:fs";
const fetchRequest = globalThis.fetch;
let trace;
const nativeFetch = async (url, options) => {
  const response = await fetchRequest(url, options);
  if (trace && new URL(url).origin === origin)
    trace.record(options?.method ?? "GET", new URL(url).pathname, response.status);
  return response;
};
const home = await realpath(await mkdtemp(join(tmpdir(), "omni-continuation-")));
const password = randomBytes(20).toString("hex");
const data = join(home, "rust");
const reference = join(home, "reference");
const env = {
  PATH: process.env.PATH,
  HOME: home,
  DATA_DIR: data,
  INITIAL_PASSWORD: password,
  JWT_SECRET: randomBytes(32).toString("hex"),
  STORAGE_ENCRYPTION_KEY: randomBytes(32).toString("hex"),
  ARENA_ELO_SYNC_ENABLED: "false",
  OPENROUTER_PROVIDER_STATS_ENABLED: "false",
  DISABLE_SQLITE_AUTO_BACKUP: "true",
  OMNIROUTE_DISABLE_MFA: "false",
  PASSKEY_MODE_OVERRIDE: "",
  API_PORT: "0",
  CLI_CONFIG_HOME: join(home, "native-config"),
  CLI_ALLOW_CONFIG_WRITES: "true",
};
let server, exit, origin, db;
async function stop() {
  db?.close();
  db = undefined;
  if (server && server.exitCode === null && server.signalCode === null) {
    server.kill();
    await exit;
  }
}
async function start(vars = {}) {
  await stop();
  const example = vars.MEDIA_FIXTURE_PORT;
  server = spawn(
    example ? "target/debug/examples/routes" : "target/debug/omniroute",
    example ? [] : ["--server"],
    {
      env: { ...env, ...vars },
      stdio: ["ignore", "pipe", "inherit"],
    }
  );
  exit = once(server, "exit");
  const [msg] = await Promise.race([
    once(server.stdout, "data"),
    exit.then(() => {
      throw Error("server exited");
    }),
  ]);
  origin = new URL(msg.toString().split(" ")[1]).origin;
  db = new DatabaseSync(join(data, "storage.sqlite"));
  db.exec("PRAGMA busy_timeout=5000");
}
let closeDb,
  cookie,
  pairs = 0;
const methods = new Set();
const auth = async () => {
  const r = await nativeFetch(origin + "/api/auth/login", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ password }),
  });
  assert.equal(r.status, 200);
  cookie = r.headers.get("set-cookie").split(";")[0];
};
const call = async (path, method = "GET", body, headers = { cookie }) =>
  nativeFetch(origin + "/api/" + path, {
    method,
    headers: { "content-type": "application/json", ...headers },
    body: typeof body === "string" || body instanceof Uint8Array ? body : JSON.stringify(body),
  });
async function pair(route, method, status, body, params = {}, extra = {}, query = "") {
  const mod = await import("../../src/app/api/" + route + "/route.ts");
  const path =
    route
      .replace("/[[...slug]]", params.slug?.length ? "/" + params.slug.join("/") : "")
      .replace(/\[(?:\.\.\.)?(\w+)\]/g, (_, k) =>
        Array.isArray(params[k]) ? params[k].join("/") : params[k]
      ) + query;
  const headers = { cookie, ...extra };
  const reference = await mod[method](
    new (await import("next/server.js")).NextRequest(origin + "/api/" + path, {
      method,
      headers: { "content-type": "application/json", ...headers },
      body: typeof body === "string" || body instanceof Uint8Array ? body : JSON.stringify(body),
    }),
    { params: Promise.resolve(params) }
  );
  const rust = await call(path, method, body, headers);
  const label = method + " " + route;
  assert.equal(reference.status, status, "TypeScript " + label);
  assert.equal(rust.status, status, "Rust " + label);
  for (const name of [
    "access-control-allow-methods",
    "access-control-allow-headers",
    "cache-control",
  ])
    if (name !== "cache-control" || reference.headers.has(name))
      assert.equal(rust.headers.get(name), reference.headers.get(name), label + " " + name);
  let sessionId;
  const normalize = async (res) => {
    const raw = await res.text();
    if (!raw || method === "HEAD") return null;
    if (route === "oauth/chatgpt/session" && body.action === "start" && status === 200) {
      const data = JSON.parse(raw);
      assert.deepEqual(Object.keys(data).sort(), ["authUrl", "expiresAt", "state"]);
      const url = new URL(data.authUrl);
      const query = url.searchParams;
      assert.equal(query.get("state"), data.state);
      assert.match(data.state, /^siwc\.[\w-]+\.[\w-]{43}$/);
      assert.equal(Buffer.from(data.state.split(".")[1], "base64url").toString(), origin);
      assert.match(query.get("ext_agent_host_id"), /^urn:uuid:[a-f0-9-]{36}$/);
      for (const name of ["nonce", "code_challenge"]) assert.match(query.get(name), /^[\w-]{43}$/);
      assert.ok(
        Number.isSafeInteger(data.expiresAt) &&
          Math.abs(data.expiresAt - Date.now() - 600000) < 10000
      );
      for (const name of ["state", "nonce", "code_challenge", "ext_agent_host_id"]) {
        assert.equal(query.getAll(name).length, 1);
        query.set(name, "generated");
      }
      query.sort();
      return url.toString();
    }
    if (route === "tools/traffic-inspector/sessions" && method === "POST" && status === 201) {
      const created = JSON.parse(raw);
      assert.match(
        created.id,
        /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
      );
      assert.ok(Math.abs(Date.parse(created.started_at) - Date.now()) < 15000);
      sessionId = res === rust ? created.id : sessionId;
      return { ...created, id: "<id>", started_at: "<time>" };
    }
    return JSON.parse(raw, (k, v) => {
      if (
        [
          "timestamp",
          ...(route === "v1/session-leases" ? ["acquiredAt", "expiresAt", "renewedAt"] : []),
          "createdAt",
          "updatedAt",
          "since",
          "checkedAt",
          "sinceIso",
          "generatedAt",
          "fiveHourWindowStartIso",
          "weeklyWindowStartIso",
        ].includes(k) &&
        v !== null
      ) {
        assert.ok(Number.isFinite(Date.parse(v)));
        return "time";
      }
      if (k === "durationMs") {
        assert.ok(Number.isFinite(v) && v >= 0);
        return "elapsed";
      }
      if (k === "requestId") {
        assert.ok(v);
        return "request";
      }
      if (k.endsWith("Path") && typeof v === "string")
        return v
          .replace(join(home, "ts-config"), "<root>")
          .replace(env.CLI_CONFIG_HOME, "<root>")
          .replace(join(home, ".pi/agent"), "<root>/.pi/agent")
          .replace(join(home, ".whycodes"), "<root>/.whycodes");
      return v;
    });
  };
  const a = await normalize(rust),
    b = await normalize(reference);
  assert.deepEqual(a, b, label);
  if (sessionId) a.id = sessionId;
  recordPair(method, "/api/" + route, status);
  trace?.paired(method, route, status);
  pairs++;
  methods.add(label);
  return a;
}
try {
  await mkdir(reference);
  await mkdir(env.CLI_CONFIG_HOME);
  Object.assign(process.env, env, {
    DATA_DIR: reference,
    CLI_CONFIG_HOME: join(home, "ts-config"),
  });
  const bin = join(home, "bin");
  await mkdir(bin);
  await (await import("node:fs/promises")).symlink(process.execPath, join(bin, "node"));
  env.PATH = process.env.PATH = bin + ":/usr/bin:/bin";
  await start();
  await auth();
  const core = await import("../../src/lib/db/core.ts");
  core.getDbInstance();
  closeDb = core.closeDbInstance;
  await (await import("../../src/lib/db/settings.ts")).updateSettings({ requireLogin: false });
  if (["stage", "remaining"].includes(process.argv[2])) {
    const suite = process.argv[2];
    const base = process.env[`RUST_${suite.toUpperCase()}_BASE`];
    if (base)
      trace = (await import("./rust-wave-coverage.mjs")).coverage(
        base,
        process.env[`RUST_${suite.toUpperCase()}_END`]
      );
    await (
      await import(`./rust-${suite}.mjs`)
    ).default({
      home,
      bin,
      data,
      call,
      pair,
      nativeFetch,
      ref: core.getDbInstance(),
      start: async (vars) => {
        await start(vars);
        await auth();
        return { db, cookie, origin };
      },
    });
    trace?.report();
    if (process.argv.includes("--report")) {
      assert.ok(trace, `--report requires RUST_${suite.toUpperCase()}_BASE`);
      const { writeFile } = await import("node:fs/promises");
      await writeFile(`target/${suite}-coverage.csv`, trace.csv());
    }
    trace = undefined;
  }
  if (process.argv[2] === "batch") {
    if (process.env.RUST_BATCH_BASE) {
      const { coverage } = await import("./rust-wave-coverage.mjs");
      trace = coverage(process.env.RUST_BATCH_BASE, process.env.RUST_BATCH_END);
    }
    await (
      await import("./rust-batch.mjs")
    ).default({
      home,
      bin,
      data,
      call,
      pair,
      start: async (vars) => {
        await start(vars);
        await auth();
        return { db, cookie, origin };
      },
    });
    trace?.report();
    trace = undefined;
  }
  if (!process.argv[2] || process.argv[2] === "cors") {
    const routes = JSON.parse(readFileSync("rust/preflights.json"));
    const failures = [];
    for (const route of Object.keys(routes)) {
      const mod = await import("../../src/app" + route + "/route.ts");
      const url = origin + route.replace(/\[\w+\]/g, "sample");
      const headers = {
        origin,
        "access-control-request-headers": "authorization, content-type",
        // Exercise the underlying OPTIONS handler. Browser preflights run in rust-server-contracts.
      };
      const ts = await mod.OPTIONS(new Request(url, { method: "OPTIONS", headers }));
      const rust = await nativeFetch(url, { method: "OPTIONS", headers });
      try {
        assert.equal(rust.status, ts.status);
        for (const h of [
          "access-control-allow-origin",
          "access-control-allow-private-network",
          "access-control-allow-methods",
          "access-control-allow-headers",
          "cache-control",
          "vary",
        ])
          assert.equal(rust.headers.get(h), ts.headers.get(h), h);
        assert.equal(await rust.text(), await ts.text());
        recordPair("OPTIONS", route, rust.status);
      } catch (e) {
        failures.push(route + " " + e.message);
      }
    }
    assert.deepEqual(failures, []);
    const route = "/api/providers/command-code/auth/callback";
    const callback = await import("../../src/app" + route + "/route.ts");
    for (const site of [
      "https://commandcode.ai",
      "https://staging.commandcode.ai",
      "https://untrusted.invalid",
    ]) {
      const init = { method: "OPTIONS", headers: { origin: site } };
      const ts = await callback.OPTIONS(new Request(origin + route, init));
      const rust = await nativeFetch(origin + route, init);
      assert.equal(rust.status, ts.status);
      for (const name of ["access-control-allow-origin", "access-control-allow-headers", "vary"]) {
        assert.equal(rust.headers.get(name), ts.headers.get(name), site + " " + name);
      }
    }
    assert.equal(
      (
        await nativeFetch(origin + route, {
          method: "POST",
          headers: { origin: "https://untrusted.invalid" },
        })
      ).status,
      403
    );
    console.log(Object.keys(routes).length, "paired browser preflights");
  }
  if (!process.argv[2] || process.argv[2] === "services")
    await (
      await import("./rust-continuation-services.mjs")
    ).default({
      call,
      pair,
      home,
      data,
      session: () => cookie,
      restart: async (vars) => {
        await start(vars);
        await auth();
        return db;
      },
    });
  if (!process.argv[2] || process.argv[2] === "cli")
    await (
      await import("./rust-continuation-cli.mjs")
    ).default({ call, pair, home, data, origin, bin, db });
  if (!process.argv[2] || process.argv[2] === "wave") {
    const freePort = async () => {
      const srv = (await import("node:net")).createServer();
      srv.listen(0, "127.0.0.1");
      await once(srv, "listening");
      const { port } = srv.address();
      srv.close();
      await once(srv, "close");
      return port;
    };
    const ports = new Set();
    while (ports.size < 3) ports.add(await freePort());
    const [openPort, darioPort, headPort] = ports;
    await start({
      OBSERVABILITY_METRICS_ENDPOINT_ENABLED: "true",
      OBSERVABILITY_METRICS_ENDPOINT_PASSWORD: "wave-metrics",
      OPENCODE_SERVER_URL: "http://127.0.0.1:" + openPort,
      DARIO_PORT: String(darioPort),
    });
    await auth();
    if (process.env.RUST_WAVE_BASE) {
      const { coverage } = await import("./rust-wave-coverage.mjs");
      trace = coverage(process.env.RUST_WAVE_BASE, process.env.RUST_WAVE_END);
    }
    await (
      await import("./rust-wave.mjs")
    ).default({
      home,
      bin,
      data,
      db,
      ref: core.getDbInstance(),
      cookie,
      origin,
      call,
      pair,
      nativeFetch,
      headPort,
    });
    trace?.report();
  }
  console.log("Continuation", pairs, "pairs", methods.size, "methods");
} finally {
  closeDb?.();
  await stop();
  await rm(home, { recursive: true, force: true });
}
