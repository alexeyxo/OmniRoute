import { paired } from "./rust-evidence.mjs";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";

// Called with the disposable SQLite stores and session of rust-dashboard-auth.
export async function checkAccess({
  origin,
  password,
  session,
  nativeFetch,
  db,
  ref,
  both,
  setting,
  options,
}) {
  const handlers = {
    "cli/tokens": await import("../../src/app/api/cli/tokens/route.ts"),
    "cli/tokens/item": await import("../../src/app/api/cli/tokens/[id]/route.ts"),
    "cli/whoami": await import("../../src/app/api/cli/whoami/route.ts"),
    "cli/connect": await import("../../src/app/api/cli/connect/route.ts"),
    "relay/tokens": await import("../../src/app/api/relay/tokens/route.ts"),
    "relay/tokens/item": await import("../../src/app/api/relay/tokens/[id]/route.ts"),
  };
  async function call(runtime, path, method = "GET", body, credential = session, status = 200) {
    const [group, route, id] = path.split("/");
    const url = origin + "/api/" + path;
    const init = credential.startsWith("auth_token=")
      ? options(method, body, credential)
      : options(method, body, "", credential ? { authorization: "Bearer " + credential } : {});
    const res =
      runtime === "rust"
        ? await nativeFetch(url, init)
        : await handlers[group + "/" + route + (id ? "/item" : "")][method](
            new Request(url, init),
            { params: Promise.resolve({ id }) }
          );
    assert.equal(res.status, status, runtime + " " + method + " " + group + "/" + route);
    const data = await res.json();
    if (data.requestId) {
      assert.ok(data.requestId);
      delete data.requestId;
    }
    assert.ok(!JSON.stringify(data).includes("tokenHash"));
    return data;
  }
  const relay = "relay/tokens",
    cli = "cli/tokens",
    connect = "cli/connect",
    who = "cli/whoami";
  // Verify both fixes against the original TS routes before checking Rust.
  for (const runtime of ["ts", "rust"]) {
    const token = await call(runtime, relay, "POST", { name: "test relay" });
    const path = relay + "/" + token.id;
    const updated = await call(runtime, path, "PATCH", {
      enabled: false,
      name: "changed",
      maxRequestsPerDay: 99,
    });
    assert.equal(updated.name, "changed");
    assert.equal(updated.enabled, false);
    assert.equal(updated.maxRequestsPerDay, 99);
    await call(runtime, path, "DELETE");
  }
  let pairs = 0;
  const compare = async (path, method, body, credential, status) => {
    const ts = await call("ts", path, method, body, credential, status);
    const rs = await call("rust", path, method, body, credential, status);
    for (const result of [ts, rs]) {
      if (result.lastUsedAt && path === who) {
        assert.ok(Date.parse(result.lastUsedAt));
        result.lastUsedAt = true;
      }
      if (result.updatedAt && method === "PATCH") {
        assert.ok(Number.isSafeInteger(result.updatedAt));
        result.updatedAt = true;
      }
    }
    assert.deepEqual(rs, ts, method + " " + path);
    const [group, resource, item] = path.split("/");
    paired(method, "/api/" + group + "/" + resource + (item ? "/[id]" : ""), status);
    pairs++;
    return rs;
  };
  setting("requireLogin", true);
  for (const route of [cli, relay, who]) await compare(route, "GET", undefined, "", 401);
  for (const route of [cli, relay, connect]) {
    await compare(route, "POST", "{", session, 400);
    await compare(route, "POST", {}, session, 400);
    await compare(route, "POST", null, session, 400);
  }
  await compare(cli, "POST", { name: "   " }, session, 400);
  await compare(
    cli,
    "POST",
    { name: "a".repeat(101), scope: "bogus", expiresInDays: 3651 },
    session,
    400
  );
  await compare(
    connect,
    "POST",
    { password: "", scope: null, expiresInDays: 0, totp: " " },
    "",
    400
  );
  await compare(connect, "POST", { password: "wrong" }, "", 401);
  await compare(who, "GET", undefined, session, 200);
  await compare(who, "GET", undefined, "oma_live_not_a_token", 401);
  await compare(
    relay,
    "POST",
    { name: "  ", comboId: "", allowedModels: ["", false], maxCostPerDay: -1, metadata: [] },
    session,
    400
  );
  await compare(relay + "/none", "PATCH", { foo: true }, session, 400);
  await compare(
    relay + "/none",
    "PATCH",
    { enabled: 1, maxTokensPerRequest: 0, maxRequestsPerMinute: 1.1 },
    session,
    400
  );
  await compare(relay + "/none", "GET", undefined, session, 404);
  await compare(relay + "/none", "PATCH", { enabled: true }, session, 404);
  await compare(relay + "/none", "DELETE", undefined, session, 200);
  await compare(cli + "/none", "DELETE", undefined, session, 404);
  setting("requireLogin", false);
  for (const route of [cli, relay]) await compare(route, "POST", { name: "anonymous" }, "", 401);
  await compare(relay, "GET", undefined, "", 401);
  setting("requireLogin", true);
  setting("oidcEnabled", true);
  setting("oidcDisablePasswordLogin", true);
  await compare(connect, "POST", { password }, "", 403);
  setting("oidcEnabled", false);
  setting("oidcDisablePasswordLogin", false);

  // Verify each implementation accepts the other's persisted credential format.
  const transfer = (runtime, table, id, secret) => {
    const [from, to] = runtime === "rust" ? [db, ref] : [ref, db];
    const row = from.prepare("SELECT * FROM " + table + " WHERE id=?").get(id);
    assert.ok(row.token_hash === createHash("sha256").update(secret).digest("hex"));
    assert.ok(!JSON.stringify(row).includes(secret));
    const keys = Object.keys(row);
    to.prepare(
      "INSERT INTO " +
        table +
        " (" +
        keys.join(",") +
        ") VALUES (" +
        keys.map(() => "?").join(",") +
        ")"
    ).run(...Object.values(row));
  };
  const mint = async (runtime, route, input) => {
    const issued = await call(runtime, route, "POST", input, route === connect ? "" : session);
    assert.ok(/^oma_live_[A-Za-z0-9_-]{43}$/.test(issued.token));
    assert.match(issued.id, /^tok_[a-f0-9-]{36}$/);
    assert.equal(issued.scope, input.scope ?? (route === connect ? "admin" : "read"));
    if (route === cli)
      assert.ok(issued.tokenPrefix === issued.token.slice(0, 15) && Date.parse(issued.createdAt));
    if (input.expiresInDays)
      assert.ok(
        Math.abs(Date.parse(issued.expiresAt) - Date.now() - 86400000 * input.expiresInDays) < 10000
      );
    transfer(runtime, "cli_access_tokens", issued.id, issued.token);
    return issued;
  };
  const read = await mint("rust", cli, { name: "  read only  ", expiresInDays: 2 });
  assert.equal(read.name, "read only");
  const write = await mint("ts", cli, { name: "editor", scope: "write" });
  const admin = await mint("rust", connect, { password });
  assert.equal(admin.name, "remote-cli");
  await mint("ts", connect, { password, scope: "read", expiresInDays: 1, name: "ci" });
  const listed = await compare(cli, "GET", undefined, session, 200);
  assert.equal(listed.tokens.length, 4);
  assert.ok(!JSON.stringify(listed).includes(read.token));
  for (const key of [read, write, admin]) {
    const info = await compare(who, "GET", undefined, key.token, 200);
    assert.equal(info.id, key.id);
    assert.equal(info.scope, key.scope);
    assert.equal(info.viaAccessToken, true);
    const stamp = () =>
      db.prepare("SELECT last_used_at FROM cli_access_tokens WHERE id=?").get(key.id).last_used_at;
    const before = stamp();
    await compare(who, "GET", undefined, key.token, 200);
    assert.equal(stamp(), before);
  }
  await compare(cli, "GET", undefined, write.token, 403);
  await compare(cli, "POST", { name: "elevate", scope: "admin" }, admin.token, 403);
  await compare(relay, "POST", { name: "elevate" }, admin.token, 403);
  const narrow = await call("rust", cli, "POST", { name: "narrow", scope: "write" }, admin.token);
  assert.equal(narrow.scope, "write");
  await call("rust", cli + "/" + narrow.id, "DELETE", undefined, admin.token);

  const authorized = (key, path, method = "GET", body) =>
    nativeFetch(
      origin + "/api/" + path,
      options(method, body, "", { authorization: "Bearer " + key.token })
    );
  for (const path of ["combos", "pricing", "pricing/defaults"]) {
    assert.equal((await authorized(read, path)).status, 200, "scoped GET " + path);
  }
  const combo = { name: "cli-access-test", models: ["openai/gpt-4o"] };
  assert.equal((await authorized(read, "combos", "POST", combo)).status, 403);
  const created = await authorized(write, "combos", "POST", combo);
  assert.ok(created.ok);
  const comboId = (await created.json()).id;
  assert.ok(comboId);
  assert.equal((await authorized(read, "combos/" + comboId)).status, 200);
  assert.equal((await authorized(write, "combos/" + comboId, "DELETE")).status, 200);
  assert.ok(!(await authorized(admin, "db-backups/export")).ok);
  const issued = await call("rust", relay, "POST", {
    name: "  Relay  ",
    allowedModels: [" one ", "two"],
    metadata: { project: "test" },
    maxCostPerDay: 2.5,
  });
  assert.ok(/^relay_[a-f0-9]{48}$/.test(issued.rawToken));
  assert.ok(issued.tokenPrefix === "rl_" + issued.rawToken.slice(6, 14));
  transfer("rust", "relay_tokens", issued.id, issued.rawToken);
  const item = relay + "/" + issued.id;
  const [first] = await compare(relay, "GET", undefined, read.token, 200);
  assert.equal(first.name, "Relay");
  assert.equal(first.allowedModels, '["one","two"]');
  assert.equal(first.metadata, undefined);
  await compare(item, "PATCH", { name: "no" }, read.token, 403);
  await compare(
    item,
    "PATCH",
    {
      enabled: false,
      description: "note",
      comboId: "combo",
      maxRequestsPerMinute: 12,
      allowedModels: ["new"],
    },
    write.token,
    200
  );
  const now = Math.floor(Date.now() / 1000);
  for (let n = 0; n < 24; n++)
    both(
      "INSERT INTO relay_logs(token_id,model,cost,created_at) VALUES(?,?,?,?)",
      issued.id,
      "test",
      0.125,
      now - (n < 21 ? n : n === 23 ? 90000 : 4000 + n)
    );
  const info = await compare(item, "GET", undefined, read.token, 200);
  assert.equal(info.logs.length, 20);
  assert.deepEqual(info.usage, {
    lastHour: { requestCount: 21, totalCost: 2.625 },
    lastDay: { requestCount: 23, totalCost: 2.875 },
  });
  assert.equal(info.metadata, '{"project":"test"}');
  await compare(item, "DELETE", undefined, write.token, 200);
  assert.equal(
    db.prepare("SELECT count(*) AS n FROM relay_logs WHERE token_id=?").get(issued.id).n,
    0
  );
  await compare(item, "GET", undefined, session, 404);
  both("UPDATE cli_access_tokens SET token_prefix=? WHERE id=?", read.tokenPrefix, write.id);
  await compare(cli + "/" + read.tokenPrefix, "DELETE", undefined, admin.token, 409);
  await compare(cli + "/" + read.id, "DELETE", undefined, admin.token, 200);
  assert.equal(
    (await compare(cli + "/" + read.id, "DELETE", undefined, session, 200)).alreadyRevoked,
    true
  );
  await compare(cli + "/" + read.tokenPrefix, "DELETE", undefined, session, 200);
  await compare(who, "GET", undefined, read.token, 401);
  assert.equal((await authorized(read, "combos")).status, 401);
  await compare(who, "GET", undefined, write.token, 401);
  setting("requireLogin", false);
  await compare(who, "GET", undefined, read.token, 401);
  await compare(cli, "GET", undefined, read.token, 401);
  setting("requireLogin", true);
  for (const invalidDate of ["bad-date", ""]) {
    both("UPDATE cli_access_tokens SET expires_at=? WHERE id=?", invalidDate, admin.id);
    await compare(who, "GET", undefined, admin.token, 401);
  }
  both("UPDATE cli_access_tokens SET expires_at=? WHERE id=?", new Date(0).toISOString(), admin.id);
  await compare(who, "GET", undefined, admin.token, 401);
  console.log(
    pairs,
    "paired CLI and relay responses, cross-runtime tokens, scopes, rolling usage, expiration and revocation passed"
  );
}
