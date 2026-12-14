import assert from "node:assert/strict";
import { join } from "node:path";
import { readFile, realpath } from "node:fs/promises";
import { createServer } from "node:net";
import { once } from "node:events";
import { DatabaseSync } from "node:sqlite";
import * as baseRelease from "../../rust/tests/stage-one/positive.mjs";
import { start, shutdown } from "./rust-server-fixture.mjs";
import { paired } from "./rust-evidence.mjs";

const sides = [],
  failures = [],
  ports = [];
let polls = 0;
const release = {
  ...baseRelease,
  async upstream(req, res) {
    const path = req.url.split("?")[0];
    const respond = (data, status = 200) => {
      req.resume();
      res.writeHead(status, { "content-type": "application/json" });
      res.end(JSON.stringify(data));
      return true;
    };
    if (path === "/fixture/api2.cursor.sh/auth/poll")
      return ++polls <= 2
        ? respond({}, 404)
        : respond({ accessToken: "sample-access", refreshToken: "sample-refresh" });
    if (path === "/fixture/api2.cursor.sh/auth/exchange_user_api_key")
      return respond({ accessToken: "fixture-bearer" });
    if (path === "/fixture/api2.cursor.sh/aiserver.v1.Demo/Example") {
      let body = "";
      for await (const chunk of req) body += chunk;
      return respond({ method: req.method, body: body ? JSON.parse(body) : null });
    }
    if (path === "/fixture/www.kimi.ai/api/auth/token/refresh")
      return respond({
        access_token:
          "e30." +
          Buffer.from(JSON.stringify({ sub: "local-kimi", exp: 2147483647 })).toString(
            "base64url"
          ) +
          ".mock",
        refresh_token: "rotated",
      });
    return baseRelease.upstream(req, res);
  },
};
async function setup(env) {
  const socket = createServer().listen(0, "127.0.0.1");
  await once(socket, "listening");
  ports.push(socket.address().port);
  env.CLIPROXYAPI_PORT = String(socket.address().port);
  await new Promise((resolve) => socket.close(resolve));
}
const dbFor = (s) => new DatabaseSync(join(s.home, "data/storage.sqlite"));
const side = (v, i) => (typeof v === "function" ? v(i) : v);
function normalize(value, i) {
  return JSON.parse(
    JSON.stringify(value, (key, v) => {
      if (v === null) return v;
      if (key === "loginUrl") {
        const u = new URL(v);
        assert.match(u.searchParams.get("challenge"), /^[A-Za-z0-9_-]{43}$/);
        assert.match(u.searchParams.get("uuid"), /^[0-9a-f-]{36}$/);
        assert.ok(!u.searchParams.has("verifier"));
        u.searchParams.set("challenge", "challenge");
        u.searchParams.set("uuid", "id");
        return u.toString();
      }
      if (
        ["createdAt", "updatedAt", "expiresAt", "refreshedAt", "syncedAt", "timestamp"].includes(
          key
        ) &&
        typeof v === "string"
      ) {
        assert.ok(Number.isFinite(Date.parse(v)));
        return "<time>";
      }
      if (["durationMs", "latencyMs"].includes(key)) {
        assert.ok(Number.isFinite(v) && v >= 0);
        return 0;
      }
      if (key === "installPath") {
        assert.equal(v, join(sides[i].home, "data/bin"));
        return "<bin>";
      }
      if (key === "pid") {
        assert.ok(Number.isInteger(v) && v > 1);
        process.kill(v, 0);
        return "<pid>";
      }
      if (key === "port") {
        assert.equal(v, ports[i]);
        return "<port>";
      }
      if (typeof v === "string" && /^[0-9a-f]{8}-[0-9a-f-]{27}$/i.test(v)) return "<id>";
      return v;
    })
  );
}
async function check(path, body, template = side(path, 0).split("?")[0], status = 200) {
  const method = body === undefined ? "GET" : "POST";
  const replies = await Promise.all(sides.map((s, i) => s(side(path, i), method, side(body, i))));
  const values = replies.map((r) => r.value);
  try {
    assert.deepEqual(
      replies.map((r) => r.status),
      [status, status]
    );
    assert.equal(replies[0].mime, replies[1].mime);
    if (template === "/api/system/version") {
      const expected = [
        JSON.parse(await readFile("package.json", "utf8")).version,
        (await readFile("rust/Cargo.toml", "utf8")).match(/^version\s*=\s*"([^"]+)"/m)[1],
      ];
      for (const [i, v] of values.entries()) {
        assert.equal(v.current, expected[i]);
        assert.equal(v.latest, v.current);
        assert.equal(v.error, "Already on latest version (" + v.current + ")");
        v.error = "Already on latest version (<version>)";
        v.current = v.latest = "<version>";
      }
    }
    const [a, b] = values.map(normalize);
    assert.deepEqual(b, a);
    paired(method, template, status);
    console.log("PASS", method, template);
  } catch (e) {
    failures.push(template);
    console.log(
      "FAIL",
      template,
      replies.map((r) => r.status),
      e.code
    );
  }
  return values;
}
async function accounts() {
  const grants = await Promise.all(sides.map((s) => s("/api/oauth/claude/authorize", "GET")));
  const linked = await check(
    "/api/oauth/claude/exchange",
    (i) => {
      const { redirectUri, codeVerifier, state } = grants[i].value;
      return { code: "synthetic", redirectUri, codeVerifier, state };
    },
    "/api/oauth/[provider]/[action]"
  );
  if (linked.every((v) => v.connection?.id)) {
    const fresh = await check(
      (i) => "/api/providers/" + linked[i].connection.id + "/refresh",
      {},
      "/api/providers/[id]/refresh"
    );
    for (const [i, r] of fresh.entries()) {
      assert.equal(r.connectionId, linked[i].connection.id);
      assert.ok(r.success && Date.parse(r.expiresAt) > Date.parse(r.refreshedAt));
    }
  }
  await check("/api/oauth/kiro/import", { refreshToken: "aorAAAAAG-test-only" });
  for (const s of sides) {
    const db = dbFor(s);
    try {
      db.prepare(
        "INSERT INTO provider_connections(id,provider,auth_type,provider_specific_data,created_at,updated_at) VALUES ('web-test','chatgpt-web-codex','apikey',?,datetime('now'),datetime('now'))"
      ).run(JSON.stringify({ connectorName: "demo", proAvailable: true }));
    } finally {
      db.close();
    }
  }
  await check(
    "/api/providers/web-test/chatgpt-web-codex-doctor",
    undefined,
    "/api/providers/[id]/chatgpt-web-codex-doctor"
  );
  await check("/api/pricing/sync", { sources: ["litellm"], dryRun: true });
  await check("/api/system/version", {});
}
async function moreProviders() {
  for (const s of sides) {
    const db = dbFor(s);
    try {
      db.exec(
        "INSERT INTO provider_connections(id,provider,auth_type,refresh_token,created_at,updated_at) VALUES('km','kimi-web','apikey','mock',datetime('now'),datetime('now')); INSERT INTO provider_connections(id,provider,auth_type,api_key,created_at,updated_at) VALUES('cursor-test','cursor-api','apikey','crsr_dummy',datetime('now'),datetime('now'))"
      );
    } finally {
      db.close();
    }
  }
  const updated = await check(
    "/api/providers/km/refresh-token",
    {},
    "/api/providers/[id]/refresh-token"
  );
  for (const [i, v] of updated.entries()) {
    assert.equal(v.user?.userId, "local-kimi");
    const db = dbFor(sides[i]);
    try {
      assert.notEqual(
        db.prepare("SELECT refresh_token FROM provider_connections WHERE id='km'").get()
          .refresh_token,
        "mock"
      );
    } finally {
      db.close();
    }
  }
  const begin = await check("/api/oauth/cursor/login/start", {});
  const poll = (i) => ({ sessionId: begin[i].sessionId });
  const pending = await check("/api/oauth/cursor/login/poll", poll);
  assert.ok(pending.every((v) => v.status === "pending"));
  const complete = await check("/api/oauth/cursor/login/poll", poll);
  assert.ok(complete.every((v) => v.connection?.provider === "cursor"));
  await check("/api/oauth/cursor/login/poll", poll, undefined, 410);
  const sessions = await Promise.all(
    sides.map(async (s) => {
      const { key } = (await s("/api/keys", "POST", { name: "cursor-cli" })).value;
      const r = await s(
        "/api/cursor-cli/auth/exchange_user_api_key",
        "POST",
        {},
        { authorization: "Bearer " + key }
      );
      assert.equal(r.status, 200);
      assert.ok(r.value.accessToken);
      return r.value.accessToken;
    })
  );
  for (const method of ["GET", "POST"]) {
    const body = method === "POST" ? { message: "test" } : undefined;
    const results = await Promise.all(
      sides.map((s, i) =>
        s("/api/cursor-cli/aiserver.v1.Demo/Example", method, body, {
          authorization: "Bearer " + sessions[i],
        })
      )
    );
    for (const r of results) {
      assert.equal(r.status, 200);
      assert.deepEqual(r.value, { method, body: body ?? null });
    }
    paired(method, "/api/cursor-cli/[...path]", 200);
  }
}
async function skills() {
  for (const source of ["skillssh", "skillsmp"]) {
    for (const s of sides)
      assert.equal((await s("/api/settings", "PATCH", { skillsProvider: source })).status, 200);
    const isMarket = source === "skillsmp";
    const path = "/api/skills/" + (isMarket ? "marketplace" : "skillssh") + "/install";
    const skill = {
      name: "example-" + source,
      version: "1.0.0",
      description: "first",
      ...(isMarket
        ? { skillMdContent: "# Demo document" }
        : { source: "fixture/example", skillId: "demo" }),
    };
    const saved = await check(path, skill);
    if (!saved.every((v) => v.id)) continue;
    const revised = await check(path, { ...skill, description: "revised" });
    const rows = sides.map((s, i) => {
      assert.equal(revised[i].id, saved[i].id);
      const db = dbFor(s);
      try {
        const rows = db
          .prepare(
            "SELECT name,api_key_id,version,description,handler,schema,enabled,mode,source_provider,tags,install_count FROM skills WHERE name=?"
          )
          .all(skill.name);
        assert.equal(rows.length, 1);
        const row = rows[0];
        assert.equal(row.description, "revised");
        assert.equal(row.source_provider, source);
        assert.equal(row.api_key_id, "system");
        assert.equal(row.mode, "auto");
        assert.ok(row.handler.endsWith("# Demo document"));
        return { ...row, schema: JSON.parse(row.schema), tags: JSON.parse(row.tags) };
      } finally {
        db.close();
      }
    });
    assert.deepEqual(rows[0], rows[1]);
  }
}
async function authorize() {
  const states = await Promise.all(
    sides.map(async (s) => (await s("/api/oauth/trae/authorize-state", "POST", {})).value.state)
  );
  const sample = "synthetic-trae-example";
  for (const expected of [true, false]) {
    const replies = await Promise.all(
      sides.map(async (s, i) => {
        assert.ok(states[i]);
        const query = new URLSearchParams({
          loginTraceID: states[i],
          host: "https://api-us-east.trae.ai",
          userJwt: JSON.stringify({ Token: sample }),
        });
        const reply = await s("/authorize?" + query, "GET");
        assert.equal(reply.status, 200);
        assert.equal(reply.mime, "text/html");
        assert.ok(!reply.value.includes(sample));
        assert.ok(reply.value.includes("postMessage"));
        const msg = JSON.parse(reply.value.match(/(?:var|const) msg\s*=\s*(\{.*?\});/)[1]);
        assert.equal(msg.loginTraceId, states[i]);
        if (msg.success) {
          const db = dbFor(s);
          try {
            assert.equal(
              db
                .prepare("SELECT provider FROM provider_connections WHERE id=?")
                .get(msg.connectionId).provider,
              "trae"
            );
          } finally {
            db.close();
          }
        }
        return { ...normalize(msg, i), loginTraceId: "<state>" };
      })
    );
    assert.deepEqual(replies[0], replies[1]);
    assert.equal(replies[0].success, expected);
  }
  paired("GET", "/authorize", 200);
}
async function versions() {
  const manager = "/api/version-manager/",
    service = "/api/services/cliproxy/",
    tool = "cliproxyapi";
  await check(manager + "check-update?tool=" + tool);
  const files = await check(manager + "install", { tool, version: "1.0.0" });
  if (!files.every((v) => v.installPath)) return;
  for (const [i, v] of files.entries()) {
    const file = await realpath(join(v.installPath, "cliproxyapi"));
    assert.ok(file.startsWith(sides[i].home + "/"));
    assert.deepEqual(await readFile(file), await readFile(join(sides[i].home, "cli-proxy-api")));
  }
  await check(manager + "check-update?tool=cliproxy");
  await check(service + "install", { version: "1.0.0" });
  await check(service + "update", {});
  const started = await check(manager + "start", { tool });
  const next = await check(manager + "restart", { tool: "cliproxy" });
  await check(manager + "stop", { tool });
  for (const [i, r] of started.entries()) {
    assert.notEqual(next[i].pid, r.pid);
    for (const pid of [r.pid, next[i].pid])
      assert.throws(() => process.kill(pid, 0), { code: "ESRCH" });
  }
}
try {
  for (const native of [false, true])
    sides.push(await start(native, [], { media: true, release, setup }));
  await accounts();
  await moreProviders();
  await skills();
  await authorize();
  await versions();
  assert.deepEqual(failures, []);
} finally {
  await shutdown();
}
