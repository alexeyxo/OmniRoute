import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { once } from "node:events";
import { spawn } from "node:child_process";
import { setTimeout as pause } from "node:timers/promises";
import { createServer } from "node:http";
import { readFile, writeFile, unlink } from "node:fs/promises";
import { join } from "node:path";
import { SignJWT } from "jose";

const feeds = {
  "/all-providers": [
    {
      slug: "p",
      displayName: "P",
      headquarters: "EU",
      statusPageUrl: null,
      byokEnabled: false,
      icon: { url: "/example" },
      dataPolicy: { training: false, retainsPrompts: true, unknown: 123 },
    },
    { slug: "q", name: "Q", dataPolicy: { training: "no" } },
    { slug: "r", name: "R", statusPageUrl: "https://example.test/status" },
    null,
  ],
  "/catalog/models": [
    { permaslug: "m", endpoint: { provider_slug: "q" } },
    { permaslug: "m", endpoint: { provider_slug: "p", variant: "fast" } },
    { permaslug: "n", endpoint: { provider_slug: "p" } },
    { permaslug: "n", endpoint: { provider_slug: "r" } },
    { permaslug: "x", endpoint: { provider_slug: "other" } },
    { permaslug: "", endpoint: { provider_slug: "bad" } },
    { permaslug: "m", endpoint: null },
  ],
  "/rankings/models?view=week": [
    { model_permaslug: "m", variant: "standard", total_prompt_tokens: 1, count: 1 },
    { model_permaslug: "m", variant: "fast", total_completion_tokens: 4, count: 2 },
    { model_permaslug: "m", variant: "fast", total_prompt_tokens: 2, count: 3 },
    { model_permaslug: "n", total_prompt_tokens: 1, count: 2 },
    { model_permaslug: "n", total_prompt_tokens: 500, count: -1 },
    null,
  ],
};
export async function statsFixture() {
  let failure = false,
    calls = 0;
  // A 503 may cancel outstanding fetches. Wait for all three reads before replying.
  const pending = [];
  const server = createServer((req, res) => {
    calls++;
    assert(!req.headers.authorization && !req.headers.cookie);
    assert(req.url in feeds);
    pending.push([req.url, res]);
    if (pending.length < 3) return;
    assert.equal(new Set(pending.map(([url]) => url)).size, 3);
    for (const [url, response] of pending.splice(0)) {
      response.writeHead(failure && url === "/catalog/models" ? 503 : 200, {
        "content-type": "application/json",
      });
      response.end(JSON.stringify({ data: feeds[url] }));
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const origin = "http://127.0.0.1:" + server.address().port;
  async function compare({ api, cookie, base, data, reference }) {
    const { NextRequest } = await import("next/server.js");
    const { GET } = await import("../../src/app/api/providers/openrouter-stats/route.ts");
    const jwt = await new SignJWT({ authenticated: true })
      .setProtectedHeader({ alg: "HS256" })
      .setExpirationTime("1h")
      .sign(new TextEncoder().encode(process.env.JWT_SECRET));
    const path = "providers/openrouter-stats";
    assert.equal((await api(path)).status, 401);
    assert.equal(calls, 0);
    const files = [data, reference].map((dir) =>
      join(dir, "cache", "openrouter-provider-stats.json")
    );
    const original = globalThis.fetch;
    async function pair(source, force = false) {
      const url = path + (force ? "?refresh=true" : "");
      const before = calls;
      const rust = await api(url, { headers: { cookie } });
      assert.equal(rust.status, 200);
      const b = await rust.json();
      assert.equal(b.meta.source, source);
      assert.equal(calls - before, source === "cache" ? 0 : 3);
      let a, reference;
      try {
        globalThis.fetch = (target, opts) => {
          const prefix = "https://openrouter.ai/api/frontend/v1";
          assert(String(target).startsWith(prefix + "/"));
          return original(origin + String(target).slice(prefix.length), opts);
        };
        reference = await GET(
          new NextRequest(base + "/api/" + url, { headers: { cookie: "auth_token=" + jwt } })
        );
        assert.equal(reference.status, 200);
        a = await reference.json();
      } finally {
        globalThis.fetch = original;
      }
      if (a.meta.cachedAt) {
        assert(Math.abs(Date.parse(a.meta.cachedAt) - Date.parse(b.meta.cachedAt)) < 3000);
        a.meta.cachedAt = b.meta.cachedAt;
      }
      assert.deepEqual(b, a);
      comparedResponses(reference, rust);
      return b;
    }
    const initial = await pair("fresh");
    assert.deepEqual(
      initial.data.map((d) => [d.slug, d.totalTokens, d.totalRequests]),
      [
        ["p", 7, 7],
        ["q", 1, 1],
        ["r", 1, 2],
        ["other", 0, 0],
      ]
    );
    await pair("cache");
    await pair("fresh", true);
    failure = true;
    await pair("error", true);
    await pair("cache");
    for (const file of files) {
      const cache = JSON.parse(await readFile(file, "utf8"));
      cache.fetchedAt = "2000-01-01T00:00:00.000Z";
      await writeFile(file, JSON.stringify(cache));
    }
    await pair("stale-cache");
    for (const file of files) await unlink(file);
    const empty = await pair("fresh");
    assert.equal(empty.meta.stale, true);
    failure = false;
    const before = calls;
    const requests = await Promise.all(
      Array.from({ length: 8 }, async () => (await api(path, { headers: { cookie } })).json())
    );
    assert.equal(calls - before, 3);
    assert(requests.every((x) => x.data.length === 4));
    console.log(
      "7 paired OpenRouter provider statistics responses and 8 concurrent cache misses passed"
    );
  }
  async function checkTimer(env, dir) {
    const before = calls;
    const child = spawn("target/debug/omniroute", ["--server"], {
      env: {
        ...env,
        DATA_DIR: dir,
        OPENROUTER_PROVIDER_STATS_ENABLED: "true",
        OPENROUTER_PROVIDER_STATS_TTL_MS: "500",
      },
      stdio: ["ignore", "pipe", "inherit"],
    });
    const exit = once(child, "exit");
    try {
      const deadline = Date.now() + 20000;
      while (calls - before < 6 && child.exitCode === null && Date.now() < deadline)
        await pause(50);
      assert(
        calls - before >= 6,
        "expected an initial refresh and a second refresh from the timer"
      );
      const cache = JSON.parse(
        await readFile(join(dir, "cache", "openrouter-provider-stats.json"), "utf8")
      );
      assert.equal(cache.data[0].slug, "p");
      assert.equal(cache.data.length, 4);
    } finally {
      child.kill("SIGTERM");
      await exit;
    }
    console.log("OpenRouter background startup and periodic refresh passed");
  }
  return {
    origin,
    compare,
    checkTimer,
    close() {
      server.closeAllConnections();
      server.close();
    },
  };
}
