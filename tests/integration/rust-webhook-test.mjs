import assert from "node:assert/strict";
import { createHmac, randomUUID } from "node:crypto";
import { once } from "node:events";
import { createServer } from "node:http";
import { comparedResponses } from "./rust-evidence.mjs";

export async function checkWebhook({ base, api, cookie, dbs }) {
  const { clearFeatureFlagOverrideCache } = await import("../../src/lib/db/featureFlags.ts");
  const { POST } = await import("../../src/app/api/webhooks/[id]/test/route.ts");
  const id = randomUUID(),
    secret = randomUUID(),
    calls = [];
  const server = createServer(async (req, res) => {
    let raw = "";
    for await (const part of req) raw += part;
    calls.push({ raw, headers: req.headers });
    if (req.url === "/redirect") res.writeHead(307, { location: "/ok" });
    else res.writeHead(req.url === "/fail" ? 503 : 200);
    res.end("private fixture response");
  }).listen(0, "127.0.0.1");
  await once(server, "listening");
  const target = "http://127.0.0.1:" + server.address().port;
  const path = "webhooks/" + id + "/test";
  const options = { method: "POST", headers: { cookie } };
  const flag = "OMNIROUTE_ALLOW_PRIVATE_PROVIDER_URLS";
  const prior = dbs.map((db) =>
    db.prepare("SELECT value FROM key_value WHERE namespace='feature_flags' AND key=?").get(flag)
  );
  function setPolicy(db, value) {
    clearFeatureFlagOverrideCache(flag);
    db.prepare("DELETE FROM key_value WHERE namespace='feature_flags' AND key=?").run(flag);
    if (value !== undefined)
      db.prepare("INSERT INTO key_value(namespace,key,value) VALUES('feature_flags',?,?)").run(
        flag,
        value
      );
  }
  async function compare(suffix, status, failureCount, signed = true) {
    for (const db of dbs)
      db.prepare("UPDATE webhooks SET url=?, secret=? WHERE id=?").run(
        target + suffix,
        signed ? secret : null,
        id
      );
    const data = [];
    for (const [i, db] of dbs.entries()) {
      const before = calls.length;
      const response =
        i === 0
          ? await api(path, options)
          : await POST(new Request(base + "/api/" + path, options), {
              params: Promise.resolve({ id }),
            });
      assert.equal(response.status, 200);
      const v = await response.json();
      assert.equal(v.status, status, JSON.stringify(v));
      assert.equal(v.delivered, status === 200);
      assert.equal(v.responseBody, status ? "<redacted: private target>" : "");
      assert.equal(calls.length - before, status === 0 ? 0 : suffix === "/redirect" ? 2 : 1);
      assert.ok(Number.isFinite(v.latencyMs) && v.latencyMs >= 0);
      assert.ok(Math.abs(Date.parse(v.payloadSent.timestamp) - Date.now()) < 15000);
      for (const { raw, headers } of calls.slice(before)) {
        assert.deepEqual(JSON.parse(raw), v.payloadSent);
        assert.equal(headers["x-webhook-timestamp"], signed ? v.payloadSent.timestamp : undefined);
        assert.equal(headers["x-webhook-event"], signed ? "test.ping" : undefined);
        assert.equal(
          headers["x-webhook-signature"],
          signed ? "sha256=" + createHmac("sha256", secret).update(raw).digest("hex") : undefined
        );
      }
      const entry = db
        .prepare("SELECT * FROM webhook_deliveries WHERE webhook_id=? ORDER BY id DESC LIMIT 1")
        .get(id);
      assert.equal(entry.status, v.delivered ? "success" : "failed");
      assert.equal(entry.http_status, status || null);
      assert.equal(entry.latency_ms, v.latencyMs);
      assert.deepEqual(JSON.parse(entry.payload_snapshot), v.payloadSent);
      const hook = db.prepare("SELECT last_status,failure_count FROM webhooks WHERE id=?").get(id);
      assert.equal(hook.last_status, status);
      assert.equal(hook.failure_count, failureCount);
      v.latencyMs = 0;
      v.payloadSent.timestamp = "<timestamp>";
      data.push({ response, v });
    }
    assert.deepEqual(data[0].v, data[1].v);
    comparedResponses(data[1].response, data[0].response);
  }
  try {
    for (const db of dbs) {
      db.prepare("INSERT INTO webhooks(id,url) VALUES(?,?)").run(id, target);
      setPolicy(db, "false");
    }
    await compare("/private", 0, 1);
    for (const db of dbs) setPolicy(db, "true");
    await compare("/fail", 503, 2);
    await compare("/redirect", 200, 0);
    await compare("/ok", 200, 0, false);
    console.log(
      "Paired webhook signatures, access controls, private response redaction and history passed"
    );
  } finally {
    server.closeAllConnections();
    server.close();
    for (const [i, db] of dbs.entries()) {
      db.prepare("DELETE FROM webhook_deliveries WHERE webhook_id=?").run(id);
      db.prepare("DELETE FROM webhooks WHERE id=?").run(id);
      setPolicy(db, prior[i]?.value);
    }
  }
}
