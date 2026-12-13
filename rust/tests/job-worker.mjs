// End-to-end job execution against a loopback provider, including recovery from
// abrupt shutdown. This process never opens the user's application database.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const home = await mkdtemp(join(tmpdir(), "omni-batch-"));
const password = randomBytes(32).toString("hex");
const seen = [];
const mock = createServer(async (req, res) => {
  let raw = "";
  for await (const chunk of req) raw += chunk;
  const body = JSON.parse(raw);
  const message = body.messages[0].content;
  seen.push({ message, model: body.model, stream: body.stream });
  if (message === "interrupt" || message === "cancel during dispatch") return;
  res.writeHead(200, { "content-type": "application/json" });
  res.end(
    JSON.stringify({
      id: "chatcmpl-local",
      object: "chat.completion",
      model: body.model,
      choices: [
        {
          index: 0,
          message: { role: "assistant", content: "reply-" + message },
          finish_reason: "stop",
        },
      ],
      usage: { prompt_tokens: 4, completion_tokens: 3, total_tokens: 7 },
    })
  );
});
mock.listen(0, "127.0.0.1");
await once(mock, "listening");
let child, exit, root, cookie;
async function start() {
  child = spawn("target/debug/omniroute", ["--server"], {
    env: {
      PATH: process.env.PATH,
      ARENA_ELO_SYNC_ENABLED: "false",
      OPENROUTER_PROVIDER_STATS_ENABLED: "false",
      API_PORT: "0",
      HOME: home,
      DATA_DIR: home,
      INITIAL_PASSWORD: password,
      REQUIRE_API_KEY: "true",
      OMNIROUTE_BATCH_POLL_MS: "100",
      BATCH_MAX_CONCURRENT: "1",
      MAX_BATCH_ITEMS: "4",
      USAGE_TOKEN_BUFFER: "0",
    },
    stdio: ["ignore", "pipe", "inherit"],
  });
  exit = once(child, "exit");
  const [line] = await Promise.race([
    once(child.stdout, "data"),
    exit.then(() => {
      throw Error("startup failed");
    }),
  ]);
  root = new URL(line.toString().split(" ")[1]).origin;
  const login = await fetch(root + "/api/auth/login", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ password }),
  });
  assert.equal(login.status, 200);
  cookie = login.headers.get("set-cookie").split(";")[0];
}
async function call(path, key, body, method = body ? "POST" : "GET", status = 200) {
  const headers = key ? { authorization: "Bearer " + key } : { cookie };
  if (body && !(body instanceof FormData)) headers["content-type"] = "application/json";
  const r = await fetch(root + path, {
    method,
    headers,
    body: body instanceof FormData ? body : JSON.stringify(body),
  });
  const text = await r.text();
  if (
    r.status !== status &&
    !(
      r.status === 201 &&
      status === 200 &&
      method === "POST" &&
      ["/api/keys", "/api/providers", "/api/provider-nodes"].includes(path)
    )
  )
    assert.fail(method + " " + path + " received " + r.status + " " + text.slice(0, 150));
  return path.endsWith("/content") && status === 200 ? text : JSON.parse(text);
}
const endpoint = "/v1/chat/completions";
const item = (message, model = "test/model") =>
  JSON.stringify({
    custom_id: message,
    method: "POST",
    url: endpoint,
    body: { stream: true, model, messages: [{ role: "user", content: message }] },
  });
async function file(key, text) {
  const data = new FormData();
  data.set("file", new Blob([text]), "input.jsonl");
  data.set("purpose", "batch");
  return (await call("/v1/files", key, data)).id;
}
const config = (id) => ({
  input_file_id: id,
  endpoint,
  completion_window: "24h",
  output_expires_after: { anchor: "created_at", seconds: 3600 },
});
async function submit(key, text) {
  const id = await file(key, text);
  return call("/v1/batches", key, config(id));
}
async function waitFor(check) {
  const until = Date.now() + 12000;
  while (Date.now() < until) {
    const result = await check();
    if (result) return result;
    await delay(60);
  }
  throw Error("Timed out waiting for " + check);
}
function waitState(key, id, status) {
  return waitFor(async () => {
    const result = await call("/api/v1/batches/" + id, key);
    if (result.status === status) return result;
    assert(!["completed", "failed", "cancelled"].includes(result.status), JSON.stringify(result));
  });
}
try {
  await start();
  const dbSettings = "/api/settings/database";
  await call(
    dbSettings,
    null,
    {
      optimization: { cacheSize: 8192, scheduledVacuum: "never" },
      retention: { callLogs: 31 },
    },
    "PATCH"
  );
  const { node } = await call("/api/provider-nodes", null, {
    name: "Local",
    prefix: "test",
    apiType: "chat",
    baseUrl: "http://127.0.0.1:" + mock.address().port + "/v1",
  });
  await call("/api/providers", null, { provider: node.id, name: "Mock", apiKey: "upstream-test" });
  const a = (await call("/api/keys", null, { name: "First", allowedModels: ["test/model"] })).key;
  const b = (await call("/api/keys", null, { name: "Second" })).key;
  assert(a && b && a !== b);
  const input = await file(a, item("first") + "\n\n" + item("denied", "test/private"));
  const other = await file(b, "invalid");
  await call("/v1/files/" + input, b, undefined, "GET", 404);
  await call("/v1/files/" + input + "/content", b, undefined, "GET", 404);
  await call("/v1/files/" + input, b, undefined, "DELETE", 404);
  await call("/v1/batches", b, config(input), "POST", 400);
  assert.deepEqual(await call("/v1/files?after=" + other, a), await call("/v1/files", a));
  const job = await call("/v1/batches", a, config(input));
  await call("/v1/batches/" + job.id + "/cancel", b, {}, "POST", 404);
  assert.equal((await call("/v1/batches", b)).total_count, 0);
  assert.equal((await call("/api/batches", b)).batches.length, 0);
  await call("/api/batches/" + job.id, b, undefined, "GET", 404);
  await call("/api/files/" + input + "/content", b, undefined, "GET", 404);
  assert.equal((await call("/api/batches/" + job.id, a)).batch.id, job.id);
  assert.deepEqual(
    (await call("/api/files", b)).files.map((f) => f.id),
    [other]
  );
  const result = await waitState(a, job.id, "completed");
  assert.deepEqual(result.request_counts, { total: 2, completed: 1, failed: 1 });
  assert.equal(result.usage.total_tokens, 7);
  assert.deepEqual(seen, [{ message: "first", model: "model", stream: false }]);
  const output = "/v1/files/" + result.output_file_id;
  assert.equal((await call(output, a)).expires_at, job.created_at + 3600);
  await call(output + "/content", b, undefined, "GET", 404);
  const line = JSON.parse(await call(output + "/content", a));
  assert.equal(line.custom_id, "first");
  assert.equal(line.response.body.choices[0].message.content, "reply-first");
  const failed = JSON.parse(await call("/v1/files/" + result.error_file_id + "/content", a));
  assert.equal(failed.response.status_code, 403);
  assert.equal(
    (await call("/v1/batches/delete-completed", b, undefined, "DELETE")).deletedBatches,
    0
  );
  assert.equal(
    (await call("/v1/batches/delete-completed", a, undefined, "DELETE")).deletedFiles,
    3
  );
  const invalid = await submit(a, item("no call") + "\nBAD");
  const rejected = await waitState(a, invalid.id, "failed");
  assert.equal(rejected.errors[0].message, "Line 2 is not valid JSON");
  assert.deepEqual(rejected.request_counts, { total: 2, completed: 0, failed: 2 });
  const over = await submit(a, Array(5).fill(item("too many")).join("\n"));
  assert.match((await waitState(a, over.id, "failed")).errors[0].message, /MAX_BATCH_ITEMS/);
  assert.equal(seen.length, 1);
  const kill = await submit(a, item("cancel during dispatch") + "\n" + item("never"));
  await waitFor(() => seen.some((v) => v.message === "cancel during dispatch"));
  await call("/v1/batches/" + kill.id + "/cancel", a, {});
  await waitState(a, kill.id, "cancelled");
  const recovering = await submit(a, [item("before"), item("interrupt"), item("after")].join("\n"));
  await waitFor(() => seen.some((v) => v.message === "interrupt"));
  child.kill("SIGKILL");
  await exit;
  await start();
  const restored = await call(dbSettings);
  assert.equal(restored.optimization.scheduledVacuum, "never");
  assert.equal(restored.retention.callLogs, 31);
  const { stats } = await call(dbSettings + "/refresh-stats", null, {});
  assert.equal(stats.cacheSize, -8192);
  const done = await waitState(a, recovering.id, "completed");
  assert.deepEqual(done.request_counts, { total: 3, completed: 2, failed: 1 });
  assert.equal(done.usage.total_tokens, 14);
  assert.deepEqual(
    seen.map((s) => s.message),
    ["first", "cancel during dispatch", "before", "interrupt", "after"]
  );
  const err = JSON.parse(await call("/v1/files/" + done.error_file_id + "/content", a));
  assert.match(err.error.message, /not replayed/);
  const results = (await call("/v1/files/" + done.output_file_id + "/content", a))
    .split("\n")
    .map((s) => JSON.parse(s).custom_id);
  assert.deepEqual(results, ["before", "after"]);
  console.log("Batch dispatch, key isolation, cancellation, limits and restart recovery passed");
} finally {
  if (child && child.exitCode === null && child.signalCode === null) {
    child.kill("SIGTERM");
    await exit;
  }
  mock.closeAllConnections();
  mock.close();
  await rm(home, { recursive: true, force: true });
}
