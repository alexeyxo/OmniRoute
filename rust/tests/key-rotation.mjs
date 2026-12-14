import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { randomUUID, createHash } from "node:crypto";

export async function checkRotation({ api, base, cookie, dbs }) {
  const { POST } = await import("../../src/app/api/keys/[id]/regenerate/route.ts");
  const { decryptApiKeySecret } = await import("../../src/lib/db/apiKeys/secretAtRest.ts");
  const { parseApiKey } = await import("../../src/shared/utils/apiKey.ts");
  const [db, ref] = dbs,
    headers = { cookie, "content-type": "application/json" };
  const machine = "0000000000000000",
    id = randomUUID(),
    system = randomUUID(),
    old = randomUUID();
  const auth = async (value) =>
    (await fetch(base + "/v1/models", { headers: { authorization: "Bearer " + value } })).status;
  const send = (path, data) => api(path, { headers, method: "POST", body: JSON.stringify(data) });
  const rotate = (keyId) => send("keys/" + keyId + "/regenerate");
  const read = (d, keyId) =>
    d.prepare("SELECT key,key_hash,key_prefix,allowed_models FROM api_keys WHERE id=?").get(keyId);
  function checkStored(d, keyId, token) {
    const row = read(d, keyId);
    assert(row.key.startsWith("enc:v1:"));
    assert(decryptApiKeySecret(row.key) === token);
    assert(row.key_hash === createHash("sha256").update(token).digest("hex"));
    assert(row.key_prefix === token.slice(0, 12));
    assert(parseApiKey(token)?.isNewFormat);
  }
  for (const d of dbs) {
    const add = d.prepare(
      "INSERT INTO api_keys(id,name,key,source,allowed_models,created_at) VALUES(?,'rotation',?,?,'[\"fixture/*\"]',datetime('now'))"
    );
    add.run(id, old, "manual");
    add.run(system, randomUUID(), "system");
  }
  assert.equal((await api("keys/" + id + "/regenerate", { method: "POST" })).status, 401);
  assert.equal(await auth(old), 200);
  async function compare(keyId, status) {
    const ts = await POST(
      new Request(base + "/api/keys/" + keyId + "/regenerate", { headers, method: "POST" }),
      { params: Promise.resolve({ id: keyId }) }
    );
    const rs = await rotate(keyId);
    assert.equal(ts.status, status, "TS rotation");
    assert.equal(rs.status, status, "native rotation");
    comparedResponses(ts, rs);
    const a = await ts.json(),
      b = await rs.json();
    if (status !== 200) {
      assert.deepEqual(b, a);
      return;
    }
    assert.equal(rs.headers.get("cache-control"), "no-store");
    const { key: tsKey, ...ta } = a,
      { key: token, ...rb } = b;
    assert.deepEqual(rb, ta);
    for (const [d, k] of [
      [ref, tsKey],
      [db, token],
    ]) {
      assert(k !== old && parseApiKey(k)?.machineId === machine);
      checkStored(d, id, k);
      assert.equal(read(d, id).allowed_models, '["fixture/*"]');
    }
    return token;
  }
  await compare("absent", 404);
  const original = read(db, system).key;
  await compare(system, 403);
  assert(read(db, system).key === original);
  const token = await compare(id, 200);
  assert.equal(await auth(old), 401);
  assert.equal(await auth(token), 200);
  const row = read(db, id);
  for (const value of [row.key, row.key_hash]) assert.equal(await auth(value), 401);
  const listing = await (await api("keys", { headers })).text();
  for (const value of [row.key, row.key_hash, token]) assert(!listing.includes(value));
  assert.equal((await api("keys/" + id + "/reveal", { headers })).status, 403);
  const audit = db
    .prepare("SELECT details FROM audit_log WHERE target=? AND action='apiKey.regenerate'")
    .all(id);
  assert.deepEqual(
    audit.map((x) => JSON.parse(x.details)),
    [{ name: "rotation" }]
  );
  const next = await compare(id, 200);
  assert.equal(await auth(token), 401);
  assert.equal(await auth(next), 200);
  const create = await send("keys", { name: "new-key" });
  assert.equal(create.status, 201);
  const created = await create.json();
  checkStored(db, created.id, created.key);
  assert.equal(await auth(created.key), 200);
  const dump = await (await api("settings/export-json", { headers })).json();
  const exported = dump.apiKeys.find((k) => k.id === id);
  assert(!JSON.stringify(dump).includes(next));
  assert(!JSON.stringify(dump).includes(original));
  const restore = (key) => send("settings/import-json", { apiKeys: [key] });
  assert.equal((await restore({ ...exported, id: randomUUID(), keyHash: "invalid" })).status, 400);
  assert.equal((await api("keys/" + id, { method: "DELETE", headers })).status, 200);
  assert.equal(await auth(next), 401);
  assert.equal((await restore(exported)).status, 200);
  checkStored(db, id, next);
  assert.equal(await auth(next), 200);
  console.log(
    "4 paired rotations, encrypted issuance, old token rejection, audit and backup round-trip passed"
  );
}
