import { paired } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";
import { setTimeout as delay } from "node:timers/promises";

export async function checkDelivery({ base, api, cookie, dbs }) {
  const { buildOtlpPayload, otlpHttpConfigSchema } =
    await import("../../src/lib/logExport/destinations/otlpHttp.ts");
  const { getCallLogsForExport } = await import("../../src/lib/usage/callLogExportSource.ts");
  const { decrypt } = await import("../../src/lib/db/encryption.ts");
  const calls = [],
    replies = [];
  const server = createServer(async (req, res) => {
    let body = "";
    for await (const data of req) body += data;
    calls.push({ headers: req.headers, payload: JSON.parse(body) });
    const [code = 200, response = "{}"] = await (replies.shift() ?? []);
    res.writeHead(code, { "content-type": "application/json" });
    res.end(response);
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const cfg = {
    endpoint: "http://127.0.0.1:" + server.address().port + "/v1/traces",
    headers: { "X-Example": "test-private-value" },
    paths: ["/v1/chat/completions"],
    requestHeaderAllowlist: ["x-example", "user-agent"],
  };
  const path = "log-export/destinations";
  const headers = { cookie, "content-type": "application/json" };
  const ids = [];
  async function request(suffix, method = "POST", data, status = 200) {
    const res = await api(path + suffix, { method, headers, body: JSON.stringify(data) });
    const text = await res.text();
    assert.doesNotMatch(text, /test-private-value|untrusted-error/);
    assert.equal(res.status, status, text.slice(0, 200));
    return JSON.parse(text);
  }
  async function create(data) {
    const { destination } = await request(
      "",
      "POST",
      {
        name: "delivery",
        type: "otlp-http",
        enabled: false,
        config: cfg,
        batchSize: 1,
        startFromCurrentPosition: true,
        ...data,
      },
      201
    );
    ids.push(destination.id);
    return "/" + destination.id;
  }
  function seed(id, path = "/v1/chat/completions") {
    for (const db of dbs)
      db.prepare(
        "INSERT INTO call_logs(id,timestamp,path,status,duration,model,provider,tokens_in,tokens_out,api_key_id,api_key_name) VALUES(?,?,?,?,?,?,?,?,?,?,?)"
      ).run(
        "send-" + id,
        "2026-12-01T12:00:00.120Z",
        path,
        200,
        115,
        "model-a",
        "provider-a",
        11,
        23,
        "key-id-fixture",
        "key-name-fixture"
      );
  }
  try {
    for (const action of ["test", "run"]) {
      const mod = await import(
        "../../src/app/api/log-export/destinations/[id]/" + action + "/route.ts"
      );
      const res = await mod.POST(
        new Request(base + "/api/" + path + "/missing/" + action, { method: "POST", headers }),
        { params: Promise.resolve({ id: "missing" }) }
      );
      assert.deepEqual(
        await request("/missing/" + action, "POST", undefined, 404),
        await res.json()
      );
      assert.equal((await api(path + "/missing/" + action, { method: "POST" })).status, 401);
    }
    const { POST: add } = await import("../../src/app/api/log-export/destinations/route.ts");
    const { deleteLogExportDestination } =
      await import("../../src/lib/db/logExportDestinations.ts");
    const config = {
      name: "delivery",
      type: "otlp-http",
      enabled: false,
      config: cfg,
      batchSize: 1,
      startFromCurrentPosition: true,
    };
    const created = await add(
      new Request(base + "/api/" + path, {
        method: "POST",
        headers,
        body: JSON.stringify(config),
      })
    );
    assert.equal(created.status, 201);
    const { destination: reference } = await created.json();
    try {
      const native = await create(config);
      seed("paired");
      for (const action of ["test", "run", "run"]) {
        const { POST } = await import(
          "../../src/app/api/log-export/destinations/[id]/" + action + "/route.ts"
        );
        const id = reference.id;
        const response = await POST(
          new Request(base + "/api/" + path + "/" + id + "/" + action, { method: "POST", headers }),
          { params: Promise.resolve({ id }) }
        );
        assert.equal(response.status, 200);
        const ts = await response.json();
        const rs = await request(native + "/" + action);
        for (const [body, expectedId, db] of [
          [ts, id, dbs[1]],
          [rs, native.slice(1), dbs[0]],
        ]) {
          if (action === "test") assert.equal(body.ok, true);
          else {
            const { result } = body;
            assert.equal(result.success, true);
            assert.equal(result.destinationId, expectedId);
            assert.equal(
              result.cursorRowId,
              db.prepare("SELECT rowid FROM call_logs WHERE id='send-paired'").get().rowid
            );
            result.destinationId = "<id>";
            result.cursorRowId = "<rowid>";
          }
        }
        assert.deepEqual(rs, ts);
        paired("POST", "/api/" + path + "/[id]/" + action, 200);
      }
      assert.equal(calls.length, 4);
      assert.deepEqual(calls[0].payload, { resourceSpans: [] });
      assert.deepEqual(calls[1].payload, calls[0].payload);
      assert.equal(calls[2].payload.resourceSpans.length, 1);
      assert.deepEqual(calls[3].payload, calls[2].payload);
      for (const call of calls) assert.equal(call.headers["x-example"], "test-private-value");
      calls.length = 0;
    } finally {
      deleteLogExportDestination(reference.id);
      for (const db of dbs) db.exec("DELETE FROM call_logs WHERE id='send-paired'");
    }
    const invalid = await create({
      type: "bigquery",
      config: {
        projectId: "project",
        datasetId: "logs",
        tableId: "table",
        serviceAccountJson: "bad-json",
      },
    });
    assert.deepEqual(await request(invalid + "/test"), {
      ok: false,
      detail: "Service account key is not valid JSON",
    });
    const dest = await create({});
    const run = async () => (await request(dest + "/run")).result;
    assert.deepEqual(await request(dest + "/test"), { ok: true, detail: "OTLP/HTTP status 200" });
    assert.deepEqual(calls.at(-1).payload, { resourceSpans: [] });
    assert.equal(calls.at(-1).headers["x-example"], "test-private-value");
    assert.equal((await run()).exported, 0);
    const start = dbs[1].prepare("SELECT COALESCE(MAX(rowid),0) AS n FROM call_logs").get().n;
    seed(1);
    seed(2);
    const rows = getCallLogsForExport(start, 10).map((r) => r.record);
    assert.equal(rows.length, 2);
    const expected = rows.map((r) => buildOtlpPayload([r], otlpHttpConfigSchema.parse(cfg)));
    dbs[0]
      .prepare("UPDATE call_logs SET request_body=? WHERE id='send-1'")
      .run('{"private":"never by default"}');
    replies.push(
      [503, "untrusted-error"],
      [200],
      [200, '{"partialSuccess":{"rejectedSpans":"1"}}']
    );
    const partial = await run();
    assert.equal(
      partial.error,
      "OTLP/HTTP collector reported partial success (1 spans not acknowledged)",
      JSON.stringify(partial)
    );
    assert.equal(partial.exported, 1);
    assert.equal(partial.batches, 1);
    assert.equal(partial.pendingAfterRun, 1);
    assert.equal(partial.success, false);
    assert.deepEqual(
      calls.slice(1).map((c) => c.payload),
      [expected[0], ...expected]
    );
    for (const [reply, error] of [
      [[400, "untrusted-error"], "permanent status 400"],
      [[200, "untrusted-error"], "invalid acknowledgement"],
      [[200, " ".repeat(65537)], "exceeds the response size limit"],
    ]) {
      replies.push(reply);
      const failed = await run();
      assert(failed.error.includes(error));
      assert.equal(failed.cursorRowId, partial.cursorRowId);
      assert.deepEqual(calls.at(-1).payload, expected[1]);
    }
    const resume = Promise.withResolvers();
    replies.push(resume.promise);
    const before = calls.length;
    const pending = run();
    try {
      for (let i = 0; i < 100 && calls.length === before; i++) await delay(20);
      assert.equal(calls.length, before + 1);
      seed(3, "/ignore");
      const duplicate = await run();
      assert.equal(duplicate.skipped, true);
      assert.equal(calls.length, before + 1);
    } finally {
      resume.resolve([200]);
    }
    const resumed = await pending;
    assert.equal(resumed.exported, 1);
    assert.equal(resumed.pendingAfterRun, 1);
    assert.equal((await run()).exported, 1);
    assert.equal(calls.length, before + 1);
    assert.equal((await request(dest, "GET")).destination.exportedTotal, 3);
    const lang = await create({ includeBodies: true, config: { ...cfg, langfuseMapping: true } });
    seed(4);
    const snapshot = JSON.stringify({
      headers: {
        "user-agent": "fixture",
        "X-Example": "tag",
        Authorization: "Bearer test-private-value",
      },
    });
    dbs[0]
      .prepare("UPDATE call_logs SET has_pipeline_details=1, request_body=? WHERE id='send-4'")
      .run('{"password":"test-private-value"}');
    dbs[0]
      .prepare(
        "INSERT INTO request_detail_logs(id,call_log_id,timestamp,client_request) VALUES('send-detail','send-4',datetime('now'),?)"
      )
      .run(snapshot);
    const salt = decrypt(
      JSON.parse(
        dbs[0].prepare("SELECT config FROM log_export_destinations WHERE id=?").get(lang.slice(1))
          .config
      ).identitySalt
    );
    const langRow = getCallLogsForExport(start, 10).at(-1).record;
    const result = (await request(lang + "/run")).result;
    assert.equal(result.exported, 1, JSON.stringify(result));
    const last = calls.at(-1);
    assert.equal(last.headers["x-langfuse-ingestion-version"], "4");
    assert.doesNotMatch(
      JSON.stringify(last.payload),
      /test-private-value|key-id-fixture|key-name-fixture/
    );
    assert.deepEqual(
      last.payload,
      buildOtlpPayload(
        [{ ...langRow, requestBody: '{"password":"[REDACTED]"}', pipelineClientRequest: snapshot }],
        otlpHttpConfigSchema.parse({ ...cfg, identitySalt: salt, langfuseMapping: true })
      )
    );
    dbs[0].exec("DELETE FROM call_logs WHERE id LIKE 'send-%'");
    seed(5);
    const reset = await run();
    assert.equal(reset.exported, 1);
    assert(reset.cursorRowId < resumed.cursorRowId);
    console.log(
      "Log delivery passed: TS payloads, redaction, retries, partial acceptance, concurrency, high-water mark and purge recovery"
    );
  } finally {
    server.closeAllConnections();
    server.close();
    for (const id of ids) await request("/" + id, "DELETE");
    dbs[0].exec("DELETE FROM request_detail_logs WHERE id='send-detail'");
    for (const db of dbs) db.exec("DELETE FROM call_logs WHERE id LIKE 'send-%'");
  }
}
