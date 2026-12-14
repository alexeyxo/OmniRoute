import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { createServer } from "node:http";
import { once } from "node:events";

export async function checkKeyGroups({ dbs, base, api, cookie }) {
  const root = "keys/groups",
    headers = { cookie, "content-type": "application/json" };
  const list = await import("../../src/app/api/keys/groups/route.ts");
  const detail = await import("../../src/app/api/keys/groups/[id]/route.ts");
  const members = await import("../../src/app/api/keys/groups/[id]/keys/route.ts");
  const permissions = await import("../../src/app/api/keys/groups/[id]/permissions/route.ts");
  const { checkKeyModelAccess } = await import("../../src/lib/db/apiKeyGroups.ts");
  const ids = new Map();
  let count = 0;
  const keyId = randomUUID(),
    key = randomUUID();
  function normalize(a, b, k) {
    if (Array.isArray(a)) return a.map((x, i) => normalize(x, b?.[i]));
    if (a && typeof a === "object")
      return Object.fromEntries(
        Object.entries(a).map(([name, v]) => [name, normalize(v, b?.[name], name)])
      );
    if (["createdAt", "updatedAt"].includes(k)) {
      const time = (s) => Date.parse(s.endsWith("Z") ? s : s + "Z");
      assert(Math.abs(time(a) - time(b)) < 5000);
      return b;
    }
    return ids.get(a) ?? a;
  }
  async function both(method, path = "", input, status = 200) {
    const [id, section] = path.split("?")[0].split("/");
    const handler = !id ? list : !section ? detail : section === "keys" ? members : permissions;
    const options = { method, headers, body: JSON.stringify(input) };
    const url = root + (path ? "/" + path : "");
    const ts = await handler[method](new Request(base + "/api/" + url, options), {
      params: Promise.resolve({ id }),
    });
    let native = url;
    for (const [from, to] of ids) native = native.replaceAll(from, to);
    const rs = await api(native, options);
    const a = await ts.json(),
      b = await rs.json();
    assert.equal(ts.status, status, "TS " + url + " " + JSON.stringify(a).slice(0, 160));
    assert.equal(rs.status, status, "Rust " + url + " " + JSON.stringify(b).slice(0, 160));
    comparedResponses(ts, rs);
    if (status === 201 && (a.group || a.permission)) {
      const rid = (b.group ?? b.permission).id;
      assert.match(rid, /^[0-9a-f-]{36}$/);
      ids.set((a.group ?? a.permission).id, rid);
    }
    assert.deepEqual(b, normalize(a, b));
    assert(!JSON.stringify(b).includes(key));
    count++;
    return a;
  }
  for (const db of dbs)
    db.prepare(
      "INSERT INTO api_keys(id,name,key,created_at) VALUES(?,'group-test',?,datetime('now'))"
    ).run(keyId, key);
  let calls = 0;
  const upstream = createServer(async (req, res) => {
    for await (const chunk of req) void chunk;
    calls++;
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        model: "gpt-4.1",
        choices: [{ message: { role: "assistant", content: "ok" } }],
        usage: { prompt_tokens: 1, completion_tokens: 1 },
      })
    );
  });
  upstream.listen(0, "127.0.0.1");
  await once(upstream, "listening");
  try {
    assert.equal((await api(root)).status, 401);
    await both("GET");
    for (const input of [{}, { name: " " }, { name: 9, description: null }, null])
      await both("POST", "", input, 400);
    for (const path of ["gone", "gone/permissions", "gone/keys"])
      await both("GET", path, undefined, 404);
    await both("POST", "gone/keys", {}, 404);
    await both("POST", "gone/permissions", {}, 404);
    await both("PUT", "gone", { name: "no" }, 404);
    await both("DELETE", "gone", undefined, 404);
    const a = (await both("POST", "", { name: " Writers ", description: " local " }, 201)).group.id;
    const b = (await both("POST", "", { name: "Disabled" }, 201)).group.id;
    await both("GET");
    await both("GET", a);
    for (const input of [{ unknown: true }, { name: "", isActive: 0 }, { description: [] }, {}])
      await both("PUT", a, input, 400);
    await both("PUT", a, { name: "  Renamed  ", description: "now", isActive: true });
    const member = a + "/keys",
      rules = a + "/permissions";
    await both("POST", member, { keyId: " " }, 400);
    await both("POST", member, { keyId: "missing" }, 500);
    await both("DELETE", member, undefined, 400);
    await both("DELETE", member + "?keyId=missing", undefined, 404);
    for (const input of [
      {},
      { modelPattern: "", accessType: "x" },
      { modelPattern: " x ", provider: " ", accessType: "deny" },
    ])
      await both("POST", rules, input, 400);
    await both("DELETE", rules, undefined, 400);
    await both("DELETE", rules + "?permissionId=missing", undefined, 404);
    async function create(path, data) {
      const res = await api(path, { method: "POST", headers, body: JSON.stringify(data) });
      assert(res.ok, path);
      return res.json();
    }
    const { node } = await create("provider-nodes", {
      prefix: "testgroup",
      name: "Group",
      apiType: "chat",
      baseUrl: "http://127.0.0.1:" + upstream.address().port + "/v1",
    });
    const { connection } = await create("providers", {
      provider: node.id,
      name: "group",
      apiKey: "local-fixture",
    });
    const model = "testgroup/gpt-4.1";
    dbs[0]
      .prepare("INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('customModels',?,?)")
      .run(node.id, JSON.stringify([{ id: "gpt-4.1" }, { id: "gpt-4o1" }]));
    const { GET } = await import("../../src/app/api/keys/[id]/devices/route.ts");
    const { trackDevice, extractIpFromHeaders } =
      await import("../../open-sse/services/deviceTracker.ts");
    async function compareDevices(id, expected) {
      const path = "keys/" + id + "/devices";
      const reference = await GET(new Request(base + "/api/" + path, { headers }), {
        params: Promise.resolve({ id }),
      });
      const native = await api(path, { headers });
      assert.equal(reference.status, expected === null ? 404 : 200);
      assert.equal(native.status, reference.status);
      const a = await reference.json(),
        b = await native.json();
      if (expected !== null) {
        assert.equal(a.count, expected);
        for (const [i, d] of a.devices.entries()) {
          assert(Math.abs(d.lastSeen - b.devices[i].lastSeen) < 5000);
          d.lastSeen = b.devices[i].lastSeen;
        }
      }
      assert.deepEqual(b, a);
    }
    assert.equal((await api("keys/" + keyId + "/devices")).status, 401);
    await compareDevices("absent", null);
    await compareDevices(keyId, 0);
    async function probe(allowed, extra = {}) {
      const forms = ["testgroup", node.id].flatMap((p) =>
        ["gpt-4.1", p + "/gpt-4.1"].map((m) => checkKeyModelAccess(keyId, m, p))
      );
      assert.equal(forms.some((x) => x.allowed) && !forms.some((x) => x.deniedBy), allowed);
      const auth = {
        "user-agent": "test-chat",
        "x-real-ip": "192.0.2.10",
        ...extra,
        authorization: "Bearer " + key,
        "content-type": "application/json",
      };
      const models = await (await fetch(base + "/v1/models", { headers: auth })).json();
      assert.equal(
        models.data.some((m) => m.id === model),
        allowed,
        JSON.stringify(models.data.filter((m) => m.id.includes("testgroup")))
      );
      const before = calls;
      const result = await fetch(base + "/v1/chat/completions", {
        method: "POST",
        headers: auth,
        body: JSON.stringify({
          model,
          messages: [{ role: "user", content: "fixture " + randomUUID() }],
        }),
      });
      assert.equal(result.status, allowed ? 200 : 403, (await result.text()).slice(0, 132));
      assert.equal(calls - before, allowed ? 1 : 0);
      if (allowed) trackDevice(keyId, extractIpFromHeaders(auth), auth["user-agent"]);
    }
    await probe(true);
    await compareDevices(keyId, 1);
    for (let i = 0; i < 2; i++) await both("POST", member, { keyId: " " + keyId + " " }, 201);
    assert.equal((await both("GET", member)).members.length, 1);
    await probe(false, { "user-agent": "denied-client" });
    await compareDevices(keyId, 1);
    const grant = (
      await both(
        "POST",
        rules,
        { modelPattern: " gpt-4.1* ", provider: " testgroup ", accessType: "allow" },
        201
      )
    ).permission.id;
    await probe(true);
    await both("PUT", a, { isActive: false });
    await probe(false);
    await both("PUT", a, { isActive: true });
    await both("POST", b + "/keys", { keyId }, 201);
    const deny = (
      await both(
        "POST",
        b + "/permissions",
        { modelPattern: "testgroup/*", accessType: "deny" },
        201
      )
    ).permission.id;
    await both("PUT", b, { isActive: false });
    await both("GET", b);
    await both("GET", b + "/permissions");
    await both("DELETE", rules + "?permissionId=" + deny, undefined, 404);
    await probe(false);
    await both("DELETE", b + "/permissions?permissionId=" + deny);
    await probe(true, { "cf-connecting-ip": "2001:db8:5:1::4", "user-agent": "a".repeat(280) });
    await compareDevices(keyId, 2);
    const blocked = (
      await both("POST", rules, { modelPattern: "*", provider: node.id, accessType: "deny" }, 201)
    ).permission.id;
    await probe(false);
    await both("DELETE", rules + "?permissionId=" + blocked);
    await both("DELETE", b);
    await both("GET", a);
    await both("DELETE", rules + "?permissionId=" + grant);
    await probe(false);
    await both("DELETE", member + "?keyId=" + keyId);
    await probe(true, { "x-real-ip": "", "x-forwarded-for": "198.51.100.24, 192.0.2.7" });
    await compareDevices(keyId, 3);
    await probe(true, { "x-real-ip": "::ffff:192.0.2.75" });
    await compareDevices(keyId, 4);
    console.log(
      "7 paired device lists including masking, deduplication, and denied requests passed"
    );
    await both("DELETE", a);
    await both("GET");
    await api("providers/" + connection.id, { method: "DELETE", headers });
    await api("provider-nodes/" + node.id, { method: "DELETE", headers });
    dbs[0].prepare("DELETE FROM key_value WHERE namespace='customModels' AND key=?").run(node.id);
    console.log(count + " paired key-group responses and 10 catalog/chat access scenarios passed");
  } finally {
    upstream.closeAllConnections();
    upstream.close();
    for (const db of dbs) db.prepare("DELETE FROM api_keys WHERE id=?").run(keyId);
  }
}
