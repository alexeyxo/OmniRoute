// Both backends must satisfy the same assertions in separate disposable homes.
import assert from "node:assert/strict";
import { isDeepStrictEqual } from "node:util";
import { exerciseOperations } from "./rust-server-operations.mjs";
import { paired } from "./rust-evidence.mjs";
import { start, local, shutdown } from "./rust-server-fixture.mjs";
import { cliChecks } from "../../rust/tests/paired-cli.mjs";
import { protocols } from "../../rust/tests/paired-protocols.mjs";
import { storageChecks } from "../../rust/tests/paired-storage.mjs";

async function exercise(send, native) {
  const { base, home, cookie } = send;
  const checks = [],
    observations = {},
    errors = [];
  const test = (ok, message) => assert.ok(ok, message);
  const group = async (name, run) => {
    try {
      await run();
    } catch (error) {
      errors.push(name);
      console.error(
        native ? "Rust" : "TS",
        name,
        error.message.slice(0, 180),
        error.stack?.split("\n").find((line) => /(?:paired-|rust-server-)/.test(line))
      );
    }
  };
  async function api(method, resource, body, expected = {}, status = 0, template, headers) {
    const path = resource.startsWith("/") ? resource : "/api/" + resource;
    const action = method + " " + (template || path.split("?")[0]);
    const res = await send(path, method, body, headers);
    test(
      status ? res.status === status : Math.floor(res.status / 100) === 2,
      action + " status " + res.status
    );
    for (const [field, value] of Object.entries(expected)) {
      const actual = field.split(".").reduce((v, k) => v?.[k], res.value);
      test(isDeepStrictEqual(actual, value), action + " field " + field);
    }
    checks.push({ action, status: res.status, fields: Object.keys(expected) });
    return res.value;
  }
  const get = (p, fields, t) => api("GET", p, undefined, fields, 0, t);
  const post = (p, body, fields, t) => api("POST", p, body, fields, 0, t);
  const put = (p, body, fields, t) => api("PUT", p, body, fields, 0, t);
  const ctx = {
    api,
    get,
    post,
    put,
    base,
    home,
    cookie,
    checks,
    group,
    test,
    native,
    observations,
    send,
  };
  await cliChecks(ctx);
  await api("PATCH", "settings", { a2aEnabled: true }, { a2aEnabled: true });
  await protocols(ctx);
  const { node } = await post(
    "provider-nodes",
    { name: "Bench", prefix: "bench", apiType: "chat", baseUrl: local + "/v1" },
    { "node.name": "Bench" }
  );
  const { connection } = await post(
    "providers",
    { provider: node.id, apiKey: "test-only", name: "Mock" },
    { "connection.name": "Mock" }
  );
  await api("PATCH", "settings", { usageTokenBuffer: 42 });
  await get("settings", { usageTokenBuffer: 42 });
  await storageChecks(ctx);
  test(observations.archiveHasDatabase, "missing SQLite");
  await exerciseOperations({ ...ctx, node, connection, local });
  return { checks, observations, errors };
}
try {
  const commands = ["omp", "whycodes", "cline", "droid", "kilocode", "openclaw", "claude", "codex"];
  const sides = [await start(false, commands), await start(true, commands)];
  const [ts, rs] = await Promise.all(sides.map((send, i) => exercise(send, i === 1)));
  assert.deepEqual([ts.errors, rs.errors], [[], []]);
  assert.deepEqual(ts, rs);
  for (const { action, status, fields } of rs.checks) {
    if (!fields.length) continue;
    const [method, path] = action.split(" ");
    paired(method, path, status);
  }
  console.log(rs.checks.length, "paired workflow steps");
} finally {
  await shutdown();
}
