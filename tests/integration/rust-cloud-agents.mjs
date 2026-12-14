import { paired as recordPair } from "./rust-evidence.mjs";
// Compare real route handlers and outgoing requests. Only the ignored Rust
// test binary supports FIXTURE_ORIGIN. The shipped server has no override.
import assert from "node:assert/strict";
import { spawn, execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, mkdir, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { DatabaseSync } from "node:sqlite";
import "tsx/esm";

const home = await mkdtemp(join(tmpdir(), "omni-perf-cloud-"));
const reference = join(home, "reference");
const nativeFetch = globalThis.fetch;
const descriptor = Object.getOwnPropertyDescriptor(globalThis, "fetch");
const logs = [[], []];
let offline = false,
  planning = false,
  failed = false;
function reply(side, path, method, headers, body) {
  const h = new Headers(headers);
  if (
    path.startsWith("/fixture/api.github.com/") ||
    path.startsWith("/fixture/registry.npmjs.org/")
  )
    return {};
  logs[side].push({
    path,
    method,
    key: h.get("authorization") ?? h.get("x-goog-api-key"),
    body: body ? JSON.parse(body) : null,
  });
  if (method === "POST")
    return path.endsWith("/sessions") && path.includes("jules.")
      ? { name: "sessions/remote" }
      : { id: "remote", status: "active" };
  if (path.endsWith("/repositories") || path.endsWith("/sources")) return {};
  if (path.includes("/activities?"))
    return {
      activities: [
        { id: "plan", planGenerated: { plan: { steps: [{ title: "One" }, { title: "Two" }] } } },
        ...(planning
          ? []
          : [
              { id: "approve", planApproved: {} },
              { id: "progress", progressUpdated: { title: "Build", description: "OK" } },
              { id: "done", sessionCompleted: {} },
            ]),
      ],
    };
  if (failed) return { status: "ERROR", error: "Unable to finish" };
  const pr = "https://example.org/sample/pull/1";
  if (path.includes("jules."))
    return planning
      ? { state: "pending" }
      : { outputs: [{ pullRequest: { url: pr, title: "Done", description: "Commit" } }] };
  if (path.includes("devin."))
    return {
      status: "done",
      messages: [{ content: "Message" }],
      pr_url: pr,
      output: "Done",
      duration: 20,
    };
  if (path.includes("openai."))
    return {
      status: "completed",
      subagents: [{ name: "worker", status: "done" }],
      result: { pr_url: pr, commit_message: "Commit", summary: "Done" },
      elapsed_time: 18,
    };
  return {
    status: "FINISHED",
    conversation: [{ text: "Reply" }],
    target: { url: pr },
    summary: "Done",
  };
}
const fixture = createServer(async (req, res) => {
  let body = "";
  for await (const chunk of req) body += chunk;
  if (req.url === "/fixture/api.devin.ai/v1/sessions/late") {
    fixture.emit("pending-status", res);
    return;
  }
  const result = reply(0, req.url, req.method, req.headers, body);
  res.writeHead(offline ? 503 : 200, { "content-type": "application/json" });
  res.end(JSON.stringify(result));
});
let child, exit, db, ref;
try {
  await mkdir(reference);
  fixture.listen(0, "127.0.0.1");
  await once(fixture, "listening");
  const trusted = "https://dashboard.example";
  const env = {
    PATH: process.env.PATH,
    HOME: home,
    API_PORT: "0",
    CORS_ALLOWED_ORIGINS: trusted,
    INITIAL_PASSWORD: randomBytes(20).toString("hex"),
    JWT_SECRET: randomBytes(32).toString("hex"),
    STORAGE_ENCRYPTION_KEY: randomBytes(32).toString("hex"),
    FIXTURE_ORIGIN: "http://127.0.0.1:" + fixture.address().port,
    ARENA_ELO_SYNC_ENABLED: "false",
    OPENROUTER_PROVIDER_STATS_ENABLED: "false",
    DISABLE_SQLITE_AUTO_BACKUP: "true",
  };
  const build = execFileSync(
    "cargo",
    ["test", "--lib", "--no-run", "--locked", "--message-format=json"],
    { encoding: "utf8", maxBuffer: 8 * 1024 * 1024 }
  );
  const runner = build
    .trim()
    .split("\n")
    .map((x) => JSON.parse(x))
    .find((r) => r.target?.name === "omniroute" && r.profile?.test && r.executable);
  child = spawn(
    runner.executable,
    ["--ignored", "--exact", "paired::fixture_server", "--nocapture"],
    { env: { ...env, DATA_DIR: join(home, "data") }, stdio: ["ignore", "pipe", "inherit"] }
  );
  exit = once(child, "exit");
  let base;
  for await (const line of createInterface({ input: child.stdout })) {
    if (line.startsWith("Fixture ")) {
      base = line.split(" ")[1];
      break;
    }
  }
  assert.ok(base, "fixture failed to start");
  Object.assign(process.env, env, {
    DATA_DIR: reference,
    CORS_ALLOW_ALL: "false",
    CORS_ORIGIN: "",
  });
  const login = await nativeFetch(base + "/api/auth/login", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ password: env.INITIAL_PASSWORD }),
  });
  assert.equal(login.status, 200);
  const cookie = login.headers.get("set-cookie").split(";")[0];
  const localFetch = async (url, opts = {}) => {
    const u = new URL(url);
    assert.equal(u.protocol, "https:");
    const result = reply(
      1,
      "/fixture/" + u.host + u.pathname + u.search,
      opts.method || "GET",
      opts.headers,
      opts.body
    );
    return Response.json(result, { status: offline ? 503 : 200 });
  };
  // Imports can install a new proxy dispatcher. Keep provider fetches in-process
  // even when those imports try to replace the test double.
  Object.defineProperty(globalThis, "fetch", {
    configurable: true,
    get: () => localFetch,
    set: () => {},
  });
  const handlers = {
    tasks: await import("../../src/app/api/v1/agents/tasks/route.ts"),
    item: await import("../../src/app/api/v1/agents/tasks/[id]/route.ts"),
    health: await import("../../src/app/api/v1/agents/health/route.ts"),
    credentials: await import("../../src/app/api/v1/agents/credentials/route.ts"),
  };
  const { getDbInstance } = await import("../../src/lib/db/core.ts");
  const { decrypt } = await import("../../src/lib/db/encryption.ts");
  ref = getDbInstance();
  db = new DatabaseSync(join(home, "data/storage.sqlite"));
  db.exec("PRAGMA busy_timeout=5000");
  const root = base + "/api/v1/agents/";
  let pairs = 0;
  const normalize = (key, v) => {
    if (key === "requestId") {
      assert.match(v, /^[a-f0-9-]{36}$/);
      return "<uuid>";
    }
    if (["createdAt", "updatedAt", "completedAt", "timestamp"].includes(key) && v !== null) {
      assert.ok(Number.isFinite(Date.parse(v)));
      return "<date>";
    }
    if (key === "latencyMs") {
      assert.ok(v >= 0);
      return 0;
    }
    if (key === "id" && /^(task|act)_/.test(v)) {
      assert.match(v, /^(task|act)_\d{13}_[a-f0-9]{16}$/);
      return v.split("_")[0];
    }
    return v;
  };
  async function pair(path, method = "GET", body, status = 200, headers = { cookie }) {
    const [rs, ts] = Array.isArray(path) ? path : [path, path];
    const target = ts.split("?")[0];
    const [name, id] = target.split("/");
    const opts = {
      method,
      headers: { ...headers, "content-type": "application/json" },
      body: JSON.stringify(body),
    };
    assert.equal(globalThis.fetch, localFetch);
    const expected = await handlers[id ? "item" : name][method](new Request(root + ts, opts), {
      params: Promise.resolve({ id }),
    });
    const actual = await nativeFetch(root + rs, opts);
    const desc = method + " " + rs;
    for (const key of [
      "access-control-allow-methods",
      "access-control-allow-headers",
      "access-control-allow-origin",
      "access-control-allow-credentials",
      "vary",
    ]) {
      assert.equal(actual.headers.get(key), expected.headers.get(key), desc + " " + key);
    }
    const data = await Promise.all(
      [actual, expected].map(async (r) => (method === "OPTIONS" ? await r.text() : await r.json()))
    );
    assert.equal(expected.status, status, desc + " " + JSON.stringify(data[1]));
    assert.equal(actual.status, status, desc + " " + JSON.stringify(data[0]));
    const [a, b] = data.map((x) => JSON.parse(JSON.stringify(x, normalize)));
    assert.deepEqual(a, b, desc);
    const [left, right] = logs.map((log) =>
      log.splice(0).sort((x, y) => x.path.localeCompare(y.path))
    );
    assert.deepEqual(left, right, desc + " upstream");
    recordPair(method, "/api/v1/agents/" + (id ? "tasks/[id]" : name), status);
    pairs++;
    return { data: data[0], ids: data.map((x) => x.data?.id), requests: left };
  }

  for (const path of ["health", "credentials", "tasks", "tasks/missing"]) {
    for (const origin of [trusted, "https://unknown.example"])
      await pair(path, "OPTIONS", undefined, 200, { origin });
    await pair(path, "GET", undefined, 401, {});
  }
  await pair("health", "GET", undefined, 200, { cookie, origin: trusted });
  assert.equal(
    (await nativeFetch(root + "tasks", { headers: { cookie, origin: "https://unknown.example" } }))
      .status,
    401
  );
  for (const path of ["credentials", "tasks", "tasks/missing"]) {
    await pair(path, "POST", undefined, 400);
  }
  await pair("credentials");
  await pair("tasks");
  await pair("tasks", "DELETE", undefined, 400);
  await pair("tasks?id=unknown", "DELETE");
  for (const method of ["GET", "DELETE"]) await pair("tasks/missing", method, undefined, 404);
  for (const body of [{}, { action: "message", message: "" }, { action: "reject" }])
    await pair("tasks/missing", "POST", body, 400);
  await pair("tasks/missing", "POST", { action: "cancel" }, 404);
  for (const body of [{}, { providerId: "unknown", apiKey: "", baseUrl: "bad" }])
    await pair("credentials", "POST", body, 400);
  // Rows from an upgraded database can predate a current connection or
  // contain a malformed JSON field. Neither case should lose the task.
  for (const conn of [db, ref]) {
    conn.exec(`INSERT INTO cloud_agent_tasks(id,provider_id,external_id,prompt,source,options,result,activities,created_at)
    VALUES ('legacy','devin',null,'Older task','bad',null,'broken','?', '2026-01-01'),
           ('remote','jules','session','Waiting','{}','{}',null,'[]','2026-01-02'),
           ('archived','removed','id','Archived','{}','{}',null,'[]','2026-01-03')`);
  }
  const recent = await pair("tasks?limit=1x");
  assert.deepEqual(
    recent.data.data.map((t) => t.id),
    ["archived"]
  );
  await pair("tasks?limit=invalid");
  await pair("tasks?provider=devin&status=failed");
  await pair("tasks/legacy");
  await pair("tasks/remote");
  await pair("tasks/archived", "POST", { action: "cancel" }, 500);
  for (const id of ["legacy", "remote"]) {
    await pair("tasks/" + id, "POST", { action: "message", message: "Hi" }, 400);
    await pair("tasks/" + id, "POST", { action: "approve" }, 400);
  }
  await pair("tasks/remote", "POST", { action: "cancel" });
  for (const id of ["legacy", "remote", "archived"]) await pair("tasks/" + id, "DELETE");
  const source = {
    repoName: "sample",
    repoUrl: "  https://github.com/example/sample.git  ",
    branch: "feature",
    ignored: true,
  };
  const task = {
    providerId: "jules",
    prompt: "Run tests",
    source,
    options: {
      environment: { A: "value" },
      autoCreatePr: true,
      planApprovalRequired: true,
      extra: 1,
    },
    extra: true,
  };
  for (const body of [
    {},
    task,
    { ...task, prompt: "😃".repeat(5001) },
    { ...task, prompt: "😃".repeat(10001) },
    { ...task, source: { repoUrl: "bad" }, options: { environment: { A: 1 }, autoCreatePr: null } },
  ])
    await pair("tasks", "POST", body, 400);
  const providers = ["jules", "devin", "codex-cloud", "cursor-cloud"];
  for (const providerId of providers) {
    const apiKey = "fixture-" + providerId + "-1234";
    const baseUrl = providerId === "cursor-cloud" ? " https://cursor.example/v0/ " : undefined;
    await pair("credentials", "POST", { providerId, apiKey: "test" }, 201);
    await pair("credentials", "POST", { providerId, apiKey, baseUrl }, 201);
    const stored = db
      .prepare("SELECT api_key_encrypted AS key FROM cloud_agent_credentials WHERE provider_id=?")
      .get(providerId);
    assert.match(stored.key, /^enc:v1:/);
    assert.equal(decrypt(stored.key), apiKey);
  }
  await pair("credentials");
  const health = await pair("health");
  assert.equal(health.requests.length, 2);
  assert.ok(health.data.providers.every((p) => p.connected));
  offline = true;
  const unhealthy = await pair("health");
  assert.deepEqual(
    unhealthy.data.providers.filter((p) => !p.connected).map((p) => p.id),
    ["jules", "cursor-cloud"]
  );
  offline = false;
  for (const providerId of providers) {
    offline = true;
    await pair("tasks", "POST", { ...task, providerId }, 500);
    offline = false;
    const created = await pair("tasks", "POST", { ...task, providerId }, 201);
    const paths = created.ids.map((id) => "tasks/" + id);
    const jules = providerId === "jules";
    assert.equal(created.requests.length, 1);
    assert.equal(
      created.requests[0].key,
      (jules ? "" : "Bearer ") + "fixture-" + providerId + "-1234"
    );
    await pair("tasks?provider=" + providerId + "&status=absent&limit=1junk");
    planning = jules;
    if (jules) assert.equal((await pair(paths)).data.data.status, "awaiting_approval");
    await pair(paths, "POST", { action: "approve" }, jules ? 200 : 500);
    offline = true;
    await pair(paths, "POST", { action: "message", message: "Retry" }, 500);
    if (jules) await pair(paths, "POST", { action: "approve" }, 500);
    offline = false;
    await pair(paths, "POST", { action: "message", message: "Go" });
    planning = false;
    assert.equal((await pair(paths)).data.data.status, "completed");
    offline = true;
    assert.equal((await pair(paths)).data.data.status, "completed");
    offline = false;
    failed = true;
    if (!jules) assert.equal((await pair(paths)).data.data.status, "failed");
    failed = false;
    await pair(paths, "POST", { action: "cancel" });
    const cancelled = await pair(paths);
    assert.equal(cancelled.data.data.status, "cancelled");
    assert.equal(cancelled.requests.length, 0);
    await pair("tasks?status=cancelled&limit=0");
    await pair(jules ? created.ids.map((id) => "tasks?id=" + id) : paths, "DELETE");
  }
  for (const conn of [db, ref]) {
    conn.exec(
      "INSERT INTO provider_connections(id,provider,auth_type,api_key,priority,is_active,created_at,updated_at) VALUES('disabled','cursor-cloud','apikey','ignored',1,0,datetime('now'),datetime('now')),('active','cursor-cloud','apikey','preferred',2,1,datetime('now'),datetime('now'))"
    );
  }
  const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
  invalidateDbCache("connections");
  const last = await pair(
    "tasks",
    "POST",
    { providerId: "cursor-cloud", prompt: "Check", source },
    201
  );
  assert.equal(last.requests[0].key, "Bearer preferred");
  assert.equal(last.requests[0].path, "/fixture/api.cursor.com/v0/agents");
  await pair(
    last.ids.map((id) => "tasks/" + id),
    "DELETE"
  );
  await pair("tasks");
  for (const [scope, expected] of [
    ["inference", 403],
    ["manage", 200],
    ["admin", 200],
  ]) {
    const key = randomBytes(24).toString("hex");
    db.prepare(
      "INSERT INTO api_keys(id,name,key,created_at,scopes) VALUES(?,'cloud',?,datetime('now'),?)"
    ).run(scope, key, JSON.stringify([scope]));
    const res = await nativeFetch(root + "tasks", { headers: { authorization: "Bearer " + key } });
    assert.equal(res.status, expected, scope + " " + (await res.text()));
  }
  // Cancel while the Rust GET is awaiting the provider. The late reply must
  // neither resurrect the task nor replace its last saved activity.
  db.exec(`INSERT INTO cloud_agent_tasks(id,provider_id,external_id,status,prompt,source)
    VALUES('race','devin','late','running','Check cancellation','{}')`);
  const pending = once(fixture, "pending-status", { signal: AbortSignal.timeout(10000) });
  const url = root + "tasks/race";
  const syncing = nativeFetch(url, { headers: { cookie } });
  const [response] = await pending;
  const cancel = await nativeFetch(url, {
    method: "POST",
    headers: { cookie, "content-type": "application/json" },
    body: JSON.stringify({ action: "cancel" }),
    signal: AbortSignal.timeout(5000),
  });
  response.end(
    JSON.stringify({ status: "done", output: "Late result", messages: [{ content: "Late" }] })
  );
  assert.equal(cancel.status, 200);
  const cancelled = await cancel.json();
  assert.equal(cancelled.data.status, "cancelled");
  const after = await (await syncing).json();
  assert.deepEqual(after.data, cancelled.data);
  assert.equal(after.data.result, null);
  assert.deepEqual(after.data.activities, []);
  console.log(
    "Cloud Agents passed",
    pairs,
    "paired requests plus cancellation race, scope, CORS and encryption checks"
  );
} finally {
  Object.defineProperty(globalThis, "fetch", descriptor);
  db?.close();
  ref?.close();
  if (child && child.exitCode === null) {
    child.kill();
    await exit;
  }
  fixture.closeAllConnections();
  fixture.close();
  await rm(home, { recursive: true, force: true });
}
