// Compare each explicit Next.js export with Axum's Allow response without running mutations.
import "tsx/esm";
import { spawn } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { randomBytes } from "node:crypto";
import assert from "node:assert/strict";

const preflights = JSON.parse(readFileSync("rust/preflights.json", "utf8"));
const dir = await mkdtemp(join(tmpdir(), "omni-methods-"));
const password = randomBytes(20).toString("hex");
const child = spawn("target/debug/examples/routes", [], {
  env: {
    PATH: process.env.PATH,
    HOME: dir,
    DATA_DIR: dir,
    ARENA_ELO_SYNC_ENABLED: "false",
    OPENROUTER_PROVIDER_STATS_ENABLED: "false",
    API_PORT: "0",
    INITIAL_PASSWORD: password,
  },
  stdio: ["ignore", "pipe", "inherit"],
});
const done = once(child, "exit");
try {
  const line = await Promise.race([
    once(child.stdout, "data").then(([b]) => String(b)),
    done.then(() => {
      throw Error("Startup failed");
    }),
  ]);
  const origin = new URL(line.split(" ")[1]).origin;
  const ping = await fetch(origin + "/api/health/ping");
  assert.equal(ping.status, 200);
  assert.equal(ping.headers.get("cache-control"), "no-store, no-cache, must-revalidate");
  const live = await ping.json();
  assert.equal(live.status, "ok");
  assert.equal(new Date(live.timestamp).toISOString(), live.timestamp);
  assert(Number.isInteger(live.latencyMs) && live.latencyMs >= 0);
  const login = await fetch(origin + "/api/auth/login", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ password }),
  });
  assert.equal(login.status, 200);
  const cookie = login.headers.get("set-cookie").split(";")[0];
  const { markServerReady } = await import("../../src/lib/serverLifecycle.ts");
  markServerReady();
  for (const path of ["/healthz", "/livez", "/readyz"]) {
    const upstream = await import("../../src/app" + path + "/route.ts");
    for (const method of ["GET", "HEAD"]) {
      const r = await fetch(origin + path, { method });
      const reference = upstream[method]();
      assert.equal(r.status, reference.status);
      for (const name of ["cache-control", "content-type", "content-length"])
        assert.equal(r.headers.get(name), reference.headers.get(name));
      assert.equal(await r.clone().text(), await reference.text());
      assert.equal(r.headers.get("x-test-route"), path);
      assert.equal(r.headers.get("cache-control"), "no-store");
      assert.equal(r.headers.get("content-type"), "text/plain; charset=utf-8");
      assert.equal(r.headers.get("content-length"), "3");
      assert.equal(await r.text(), method === "GET" ? "ok\n" : "");
    }
  }
  const rows = readFileSync("rust/routes.csv", "utf8").trim().split("\n").slice(1);
  const table = ["route,original,registered,missing,excluded"];
  const excluded = new Set([
    "DELETE /api/cli-tools/antigravity-mitm",
    "GET /api/cli-tools/antigravity-mitm",
    "POST /api/cli-tools/antigravity-mitm",
    "GET /api/oauth/cursor/auto-import",
    "GET /api/oauth/cursor/import",
    "POST /api/oauth/cursor/import",
    "GET /api/oauth/kiro/auto-import",
    "POST /api/providers/[id]/codex-auth/apply-local",
    "POST /api/providers/[id]/codex-auth/export",
    "POST /api/providers/zed/import",
  ]);
  // The upstream matrix stays intact. The separate deployment profile is a
  // reviewed list of exact method/path pairs, never a prefix or catch-all.
  const server = process.argv.includes("--server-edition");
  const omissions = new Map();
  if (server) {
    const lines = readFileSync("rust/server-omissions.csv", "utf8").trim().split("\n");
    assert.equal(lines.shift(), "route,method,area");
    for (const line of lines) {
      const [route, method, area] = line.split(",");
      const id = method + " " + route;
      assert.ok(area && !omissions.has(id), "Invalid server scope " + id);
      omissions.set(id, area);
    }
  }
  const outside = omissions.size;
  let total = 0,
    absent = 0,
    skipped = 0;
  for (const row of rows) {
    const [route, , exports] = row.split(",");
    const verbs = exports.split(" ");
    const skip = verbs.filter((v) => excluded.delete(v + " " + route));
    skipped += skip.length;
    let allow = [];
    if (server || skip.length !== verbs.length) {
      const url =
        origin +
        route
          .split("/")
          .map((s) => (s.startsWith("[") ? "sample" : s))
          .join("/");
      const r = await fetch(url, { method: "PROPFIND", headers: { cookie }, redirect: "manual" });
      const template = r.headers
        .get("x-test-route")
        ?.replace(/\{\*[^}]+\}/g, "[...]")
        .replace(/\{[^}]+\}/g, "[]");
      const expected = route
        .replace(/\[\[\.\.\.[^\]]+\]\]/g, "[...]")
        .replace(/\[\.\.\.[^\]]+\]/g, "[...]")
        .replace(/\[(?!\.\.\.)[^\]]+\]/g, "[]");
      if (template === expected)
        allow = (r.headers.get("allow") || "").split(/,\s*/).filter(Boolean);
      if (
        route === "/dashboard/providers/services/[name]/embed/[[...path]]" &&
        verbs.includes("OPTIONS")
      ) {
        // This is a forwarded verb, with no browser preflight contract. The live
        // service fixture in rust-wave also verifies delivery to the child.
        assert.ok(allow.includes("OPTIONS"));
        const { OPTIONS } =
          await import("../../src/app/(dashboard)/dashboard/providers/services/[name]/embed/[[...path]]/route.ts");
        const init = { method: "OPTIONS", headers: { cookie } };
        const original = await OPTIONS(new Request(url, init), {
          params: Promise.resolve({ name: "sample", path: ["sample"] }),
        });
        const native = await fetch(url, init);
        assert.equal(original.status, 404);
        assert.equal(native.status, original.status);
        assert.deepEqual((await native.json()).error, (await original.json()).error);
      } else if (allow.length && verbs.includes("OPTIONS")) {
        // An explicit Axum OPTIONS route must also pass the CORS probe.
        allow = allow.filter((v) => v !== "OPTIONS");
        const requested = verbs.includes("POST") ? "POST" : "GET";
        const pre = await fetch(url, {
          method: "OPTIONS",
          headers: {
            origin,
            "access-control-request-method": requested,
          },
        });
        const editor = route.startsWith("/api/v1/vscode/") || route === "/api/v1/combos";
        const localPreflight =
          ["standard", "callback"].includes(preflights[route]) ||
          /^\/api\/v1\/(music(?!\/generations)|voices|sound-generation|speech-to-text|text-to-speech|providers\/\[provider\]\/voices)(\/|$)/.test(
            route
          ) ||
          (editor && /\/(version|tags|show|completions)$/.test(route)) ||
          route === "/a2a" ||
          route === "/api/v1/relay/chat/completions" ||
          route === "/api/v1/relay/chat/completions/bifrost" ||
          route === "/api/free-provider-rankings" ||
          route === "/api/free-tier/summary" ||
          route.startsWith("/api/radar/") ||
          route.startsWith("/api/gamification/") ||
          /^\/api\/v1\/(files|batches)(\/|$)/.test(route);
        if (
          pre.status === (localPreflight ? 204 : 200) &&
          pre.headers.get("access-control-allow-origin") ===
            (route === "/api/free-tier/summary"
              ? "*"
              : route in preflights ||
                  editor ||
                  localPreflight ||
                  route.startsWith("/api/playground/presets") ||
                  route.includes("omnirouteApiCatchAll") ||
                  route.includes("omnirouteCatchAll") ||
                  route === "/api/v1/provider-plugin-manifest" ||
                  route.startsWith("/api/v1/agents/")
                ? null
                : origin) &&
          (pre.headers.get("access-control-allow-methods") ?? "").split(/,\s*/).includes(requested)
        )
          allow.push("OPTIONS");
        await pre.arrayBuffer();
      }
      await r.arrayBuffer();
    }
    const missing = verbs.filter((m) => !allow.includes(m) && !skip.includes(m));
    if (server) {
      for (const verb of verbs) {
        const id = verb + " " + route;
        if (omissions.delete(id)) {
          assert.ok(!allow.includes(verb), "Unexpected registration outside server scope: " + id);
        } else {
          assert.ok(allow.includes(verb) && !skip.includes(verb), "Missing server method: " + id);
        }
      }
    }
    table.push(
      [
        route,
        verbs.join(" "),
        verbs
          .filter((x) => allow.includes(x) && !skip.includes(x))
          .sort()
          .join(" "),
        missing.join(" "),
        skip.join(" "),
      ].join(",")
    );

    total += verbs.length;
    absent += missing.length;
  }
  assert.equal(excluded.size, 0, "Check exclusions against upstream");
  if (server) {
    assert.deepEqual([...omissions.keys()], [], "Stale server scope");
    console.log({ serverMethods: total - outside, outsideServerScope: outside });
  }
  console.log({ total, absent, skipped, registered: total - absent - skipped });
  if (process.argv.includes("--require-complete")) assert.equal(absent, 0);
  const result = table.join("\n") + "\n";
  if (process.argv.includes("--check"))
    assert.equal(result, readFileSync("rust/methods.csv", "utf8"));
  else writeFileSync(process.env.METHOD_OUT || "rust/methods.csv", result);
} finally {
  child.kill("SIGTERM");
  await done;
  await rm(dir, { recursive: true, force: true });
}
