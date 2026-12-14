import { paired as recordPair } from "./rust-evidence.mjs";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { randomBytes } from "node:crypto";
import { mkdtemp, mkdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import "tsx/esm";
const nativeFetch = globalThis.fetch;
const home = await mkdtemp(join(tmpdir(), "omni-expansion-"));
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
};
let server, exit, origin, db, ref;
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
  server = spawn(
    vars.MEDIA_FIXTURE_PORT ? "target/debug/examples/routes" : "target/debug/omniroute",
    ["--server"],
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
    body: typeof body === "string" ? body : JSON.stringify(body),
  });
async function pair(route, method, status, body, params = {}, extra = {}) {
  const mod = await import("../../src/app/api/" + route + "/route.ts");
  const path = route
    .replace("/[[...slug]]", params.slug?.length ? "/" + params.slug.join("/") : "")
    .replace(/\[(?:\.\.\.)?(\w+)\]/g, (_, k) => params[k]);
  const headers = { cookie, ...extra };
  const reference = await mod[method](
    new Request(origin + "/api/" + path, {
      method,
      headers: { "content-type": "application/json", ...headers },
      body: typeof body === "string" ? body : JSON.stringify(body),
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
  const normalize = async (res) => {
    const raw = await res.text();
    if (!raw || method === "HEAD") return null;
    return JSON.parse(raw, (k, v) => {
      if (["timestamp", "createdAt", "updatedAt"].includes(k)) {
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
      return v;
    });
  };
  const a = await normalize(rust),
    b = await normalize(reference);
  assert.deepEqual(a, b, label);
  recordPair(method, "/api/" + route, status);
  pairs++;
  methods.add(label);
  return a;
}
try {
  await mkdir(reference);
  Object.assign(process.env, env, { DATA_DIR: reference });
  await start();
  await auth();
  const core = await import("../../src/lib/db/core.ts");
  ref = core.getDbInstance();
  closeDb = core.closeDbInstance;
  await (await import("../../src/lib/db/settings.ts")).updateSettings({ requireLogin: false });
  if (!process.argv[2] || process.argv[2] === "control") {
    for (const tool of [
      "9router",
      "cliproxy",
      "bifrost",
      "dario",
      "llmlingua",
      "openwa",
      "mux",
      "singbox",
    ]) {
      const toggles = {
        "auto-start": "auto_start",
        "auto-restart-adopted": "auto_restart_adopted",
      };
      if (["9router", "cliproxy"].includes(tool)) toggles["provider-expose"] = "provider_expose";
      for (const [slug, col] of Object.entries(toggles)) {
        const route = "services/" + tool + "/" + slug;
        for (const enabled of [true, false]) {
          await pair(route, "POST", 204, { enabled });
          for (const store of [ref, db])
            assert.equal(
              store
                .prepare("SELECT " + col + " AS flag FROM version_manager WHERE tool=?")
                .get(tool).flag,
              +enabled
            );
        }
        await pair(route, "POST", 400, "{");
        await pair(route, "POST", 400, { enabled: "false" });
        assert.equal(
          (await call(route, "POST", { enabled: true }, { cookie, "x-forwarded-for": "192.0.2.8" }))
            .status,
          403
        );
      }
    }
    console.log("Service settings passed");
    for (const path of ["[...omnirouteApiCatchAll]", "v1/[...omnirouteCatchAll]"]) {
      for (const method of ["GET", "POST", "PATCH", "DELETE", "HEAD", "PUT", "OPTIONS"])
        await pair(path, method, method === "OPTIONS" ? 200 : 404, undefined, {
          omnirouteApiCatchAll: "unmapped/one",
          omnirouteCatchAll: "unmapped/two",
        });
    }
    await pair("health", "GET", 200);
    await pair("docs/codex-cli", "GET", 200);
    const proxy = "upstream-proxy/[providerId]",
      provider = { providerId: "claude" };
    await pair(proxy, "GET", 200, undefined, provider);
    await pair(proxy, "PUT", 400, { mode: "dario" }, { providerId: "openai" });
    await pair(
      proxy,
      "PUT",
      200,
      { mode: "fallback", fallbackBackend: "dario", enabled: false },
      provider
    );
    await pair(proxy, "GET", 200, undefined, provider);
    await pair(proxy, "DELETE", 200, undefined, provider);
    await pair(proxy, "DELETE", 200, undefined, provider);
    const suite = {
      id: "fixture",
      name: " Smoke ",
      description: " Test ",
      cases: [
        {
          id: "case1",
          name: "A",
          input: { messages: [{ role: "user", content: "ping" }], max_tokens: 12 },
          expected: { strategy: "exact", value: "pong" },
          tags: ["tag"],
        },
      ],
    };
    const item = "evals/suites/[suiteId]",
      args = { suiteId: suite.id };
    await pair(item, "GET", 404, undefined, args);
    await pair("evals/suites", "POST", 400, "{");
    await pair("evals/suites", "POST", 201, suite);
    await pair(item, "PUT", 200, { ...suite, name: "changed", id: "ignored" }, args);
    await pair(item, "GET", 200, undefined, args);
    await pair("evals/[suiteId]", "GET", 200, undefined, args);
    await pair("evals", "POST", 200, { suiteId: suite.id, outputs: { case1: "pong" } });
    await pair("evals", "GET", 200);
    await pair(item, "DELETE", 200, undefined, args);
    await pair("evals/[suiteId]", "GET", 404, undefined, args);
    await pair(item, "GET", 404, undefined, args);
    const tiers = "settings/tier-config";
    await pair(tiers, "GET", 200);
    await pair(tiers, "PUT", 400, { provider: "custom", tier: "other" });
    for (const tier of ["free", "cheap", "premium", null]) {
      await pair(tiers, "PUT", 200, { provider: tier === "free" ? "Custom" : "custom", tier });
      await pair(tiers, "GET", 200);
    }
    for (const store of [ref, db])
      for (const [k, v] of [
        ["req:total", "13"],
        ["discovery:hits", "21"],
        ["req:model:claude/foo", "-1"],
        ["req:model:claude/bar", "4"],
      ])
        store
          .prepare(
            "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('ccDiscoveryMetrics',?,?)"
          )
          .run(k, v);
    await pair("settings/cc-discovery-metrics", "GET", 200);
    const { incrementCcDiscoveryHitCount } = await import("../../src/lib/db/ccDiscoveryMetrics.ts");
    const beforeHits = 21;
    await Promise.all(
      Array.from({ length: 4 }, async () => {
        incrementCcDiscoveryHitCount();
        const r = await call("v1/models", "GET", undefined, { "user-agent": "Claude-CLI/fixture" });
        assert.equal(r.status, 200);
        await r.arrayBuffer();
      })
    );
    assert.equal(
      (await pair("settings/cc-discovery-metrics", "GET", 200)).discoveryHits,
      beforeHits + 4
    );
    console.log("Controls", pairs, "paired comparisons", methods.size, "methods");
  }
  if (!process.argv[2] || process.argv[2] === "vscode") {
    await (await import("./rust-expansion-vscode.mjs")).default({ call, pair, db });
    console.log("vscode passed", pairs, "cumulative pairs", methods.size, "paired methods");
  }
  if (!process.argv[2] || process.argv[2] === "media") {
    await (
      await import("./rust-expansion-media.mjs")
    ).default({
      call,
      pair,
      restart: async (vars) => {
        await start(vars);
        await auth();
        return { db, origin };
      },
    });
    console.log("media passed", pairs, "cumulative pairs", methods.size, "paired methods");
  }
} finally {
  closeDb?.();
  await stop();
  await rm(home, { recursive: true, force: true });
}
