import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { SignJWT } from "jose";

export async function checkTemplates({ api, base, cookie, dbs }) {
  const templates = await import("../../src/app/api/key-templates/route.ts");
  const item = await import("../../src/app/api/key-templates/[id]/route.ts");
  const preview = await import("../../src/app/api/keys/[id]/template-policy/route.ts");
  const keys = await import("../../src/app/api/keys/route.ts");
  const access = await import("../../src/app/api/keys/[id]/access/route.ts");
  const { createDefaultKeyTemplatePolicy: defaults } =
    await import("../../src/shared/types/keyTemplates.ts");
  const jwt = await new SignJWT({ authenticated: true })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("1h")
    .sign(new TextEncoder().encode(process.env.JWT_SECRET));
  const ids = new Map();
  const translate = (s) => [...ids].reduce((s, [a, b]) => s.replaceAll(a, b), s);
  let count = 0;
  async function pair(method, path, body, status = 200) {
    const route =
      path === "key-templates"
        ? templates
        : path.startsWith("key-templates/")
          ? item
          : path === "keys"
            ? keys
            : path.endsWith("/access")
              ? access
              : preview;
    const options = {
      method,
      headers: { "content-type": "application/json", cookie },
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const reference = translate(path);
    const [a, b] = await Promise.all([
      api(path, options),
      route[method](
        new Request(base + "/api/" + reference, {
          ...options,
          body: options.body && translate(options.body),
          headers: { ...options.headers, cookie: "auth_token=" + jwt },
        }),
        { params: Promise.resolve({ id: reference.split("/")[1] }) }
      ),
    ]);
    const actual = await a.json(),
      expected = await b.json();
    const label = method + " " + path + " #" + ++count;
    comparedResponses(b, a);
    for (const [res, data] of [
      [b, expected],
      [a, actual],
    ]) {
      assert.equal(
        res.status,
        status,
        label + " " + (res.status >= 400 ? JSON.stringify(data) : res.status)
      );
      if (route !== access) assert.equal(res.headers.get("cache-control"), "no-store", label);
    }
    if (status === 201) {
      const id = (v) => v.template?.id ?? v.id;
      for (const v of [actual, expected]) assert.match(id(v), /^[0-9a-f-]{36}$/i);
      ids.set(id(actual), id(expected));
      if (route === keys)
        for (const v of [actual, expected]) {
          assert.ok(typeof v.key === "string" && v.key.length > 16 && v.machineId);
          delete v.key;
          delete v.machineId;
        }
    }
    function fixed(v) {
      return JSON.parse(
        JSON.stringify(v, (k, x) => {
          if (x && ["createdAt", "updatedAt", "expiresAt"].includes(k)) {
            assert.ok(
              Math.abs(Date.parse(x) - Date.now() - (k === "expiresAt" ? 3600000 : 0)) < 120000,
              label
            );
            return k;
          }
          return typeof x === "string" ? translate(x) : x;
        })
      );
    }
    assert.deepEqual(fixed(actual), fixed(expected), label);
    return actual;
  }
  const get = (path, status = 200) => pair("GET", path, undefined, status);
  const create = (data, status = 201) => pair("POST", "key-templates", data, status);
  const issue = (policy, status = 201, options = {}) =>
    pair("POST", "keys", { name: "paired template key", policy, ...options }, status);
  assert.equal((await api("key-templates")).status, 401);
  await get("key-templates");
  await get("key-templates/unknown", 404);
  await get("keys/unknown/template-policy", 404);
  await create("{", 400);
  await create({ name: "x" }, 400);
  await create({ name: "x", policy: { ...defaults(), secret: "forbidden" } }, 400);
  const bad = defaults();
  bad.key.allowedModels = ["conflict"];
  await issue(bad, 400);
  const schedule = defaults();
  schedule.key.accessSchedule = { enabled: true, from: "9", until: "18:00", days: [], tz: "UTC" };
  await issue(schedule, 400);
  const policy = defaults();
  const conn = "0b7f8f2e-4a1c-4c55-9d1e-2b8d1f0c7a11";
  Object.assign(policy.key, {
    modelAccessMode: "restricted",
    allowedModels: [],
    allowedCombos: ["gone"],
    blockedModels: ["vendor/*-preview"],
    allowedConnections: [conn],
    preferredConnections: [conn],
    noLog: true,
    isActive: false,
    isBanned: true,
  });
  policy.related.quotaLimits = { tpmLimit: 1000, rpmLimit: 10, monthlyAmountUsd: null };
  policy.related.tokenLimits = [
    {
      scopeType: "global",
      scopeValue: "",
      tokenLimit: 5000,
      resetInterval: "daily",
      resetTime: "00:00",
      enabled: true,
    },
  ];
  policy.expiry = { mode: "relative", ttlSeconds: 3600 };
  const {
    template: { id },
  } = await create({ name: " Paired template ", policy });
  const path = "key-templates/" + id;
  await create({ name: "paired TEMPLATE", policy }, 409);
  await get("key-templates");
  await get(path);
  await pair("PATCH", path, { revision: 1 }, 400);
  await pair("PATCH", path, { revision: 1, description: "revision two" });
  await pair("PATCH", path, { revision: 1, name: "stale" }, 409);
  for (const [section, key, value] of [
    ["key", "proxyId", conn],
    ["related", "groupIds", [conn]],
  ]) {
    const blocked = structuredClone(policy);
    blocked[section][key] = value;
    await issue(blocked, 422);
  }
  const fromKeyId = (await issue(policy, 201, { templateRef: { id, revision: 1 } })).id;
  const captured = await get("keys/" + fromKeyId + "/template-policy");
  assert.equal(captured.policy.key.isBanned, false);
  const from = { fromKeyId, name: "Snapshot of paired key" };
  await create(from, 409);
  const saved = await create({
    ...from,
    acknowledge: captured.warnings.filter((w) => w.requiresAcknowledgement).map((w) => w.code),
  });
  const current = await issue(defaults(), 201, { templateRef: { id, revision: 2 } });
  assert.equal(current.templateRef.status, "current");
  for (const [i, db] of dbs.entries()) {
    const target = i ? translate(current.id) : current.id;
    db.prepare("UPDATE api_keys SET allowed_models='{' WHERE id=?").run(target);
  }
  await get("keys/" + current.id + "/template-policy", 422);
  for (const [i, db] of dbs.entries())
    db.prepare("UPDATE api_keys SET allowed_models='[]' WHERE id=?").run(
      i ? translate(current.id) : current.id
    );
  await pair("DELETE", path);
  await pair("DELETE", path, undefined, 404);
  await get("keys/" + fromKeyId + "/template-policy");
  const issued = await issue(defaults(), 201, { templateRef: { id, revision: 2 } });
  const assign = (body, status) => pair("POST", "keys/" + issued.id + "/access", body, status);
  await pair("POST", "keys/unknown/access", { add: { models: ["X"] } }, 404);
  for (const invalid of [
    "{",
    {},
    { add: { models: [" "] } },
    { remove: { combos: ["x".repeat(201)] } },
  ])
    await assign(invalid, 400);
  await assign({ remove: { models: ["A"], combos: ["X"] } });
  await assign({ add: { models: ["A"] } }, 409);
  await assign({ add: { combos: ["X"] } }, 409);
  await assign(
    { add: { models: ["A"] }, remove: { models: ["A"] }, switchToRestricted: true },
    400
  );
  await assign(
    { add: { combos: ["X"] }, remove: { combos: ["combo/X"] }, switchToRestricted: true },
    400
  );
  await assign({
    add: { models: [" A ", "B", "A"], combos: ["combo/X", "X", "Y"] },
    switchToRestricted: true,
    ignored: true,
  });
  await assign({ add: { models: ["A"], combos: ["X"] } });
  await assign({ add: { models: Array.from({ length: 1000 }, (_, i) => "m" + i) } }, 400);
  await assign({ remove: { models: ["A", "B"], combos: ["X", "combo/Y"] } });
  await get("keys/" + issued.id + "/template-policy");
  const edits = await Promise.all(
    ["C", "D"].map((model) =>
      api("keys/" + issued.id + "/access", {
        method: "POST",
        headers: { cookie, "content-type": "application/json" },
        body: JSON.stringify({ add: { models: [model] } }),
      })
    )
  );
  assert.ok(edits.every((r) => r.status === 200));
  assert.deepEqual(
    JSON.parse(
      dbs[0].prepare("SELECT allowed_models FROM api_keys WHERE id=?").get(issued.id).allowed_models
    ).sort(),
    ["C", "D"]
  );
  const snapshot = saved.template.id;
  dbs.forEach((db, i) =>
    db
      .prepare("UPDATE key_templates SET policy='{' WHERE id=?")
      .run(i ? translate(snapshot) : snapshot)
  );
  await get("key-templates");
  await get("key-templates/" + snapshot, 422);
  await pair("DELETE", "key-templates/" + snapshot);
  const db = dbs[0];
  const keysCount = () => db.prepare("SELECT count(*) n FROM api_keys").get().n;
  const before = keysCount();
  db.exec(
    "CREATE TRIGGER fail_template BEFORE INSERT ON api_key_quota_limits BEGIN SELECT RAISE(ABORT,'fixture'); END"
  );
  try {
    const failed = await api("keys", {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify({ name: "rollback", policy }),
    });
    assert.equal(failed.status, 500);
    assert.equal(keysCount(), before);
  } finally {
    db.exec("DROP TRIGGER fail_template");
  }
  console.log(count + " paired template and key access cases, transactional rollback passed");
}
