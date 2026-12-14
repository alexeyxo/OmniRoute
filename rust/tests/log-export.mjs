import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
export async function checkLogExport({ api, base, cookie, dbs }) {
  const { getJobRegistry } = await import("../../src/lib/jobRegistry/index.ts");
  const { registerLogExportJob } = await import("../../src/lib/jobs/logExportJob.ts");
  registerLogExportJob(getJobRegistry());
  const ids = new Map();
  const { decrypt } = await import("../../src/lib/db/encryption.ts");
  let checks = 0;
  function normalize(a, b) {
    if (Array.isArray(a)) return a.map((v, i) => normalize(v, b?.[i]));
    if (a && typeof a === "object")
      return Object.fromEntries(
        Object.entries(a).map(([k, v]) => {
          if (["createdAt", "updatedAt"].includes(k)) {
            assert(Math.abs(Date.parse(v) - Date.parse(b?.[k])) < 10000);
            return [k, b[k]];
          }
          return [k, normalize(v, b?.[k])];
        })
      );
    return ids.get(a) ?? a;
  }
  async function both(method, path, input, status = 200) {
    const [section, id] = path.split("/");
    const handler = await import(
      "../../src/app/api/log-export/" + section + (id ? "/[id]" : "") + "/route.ts"
    );
    const opts = {
      method,
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify(input),
    };
    const ts = await handler[method](new Request(base + "/api/log-export/" + path, opts), {
      params: Promise.resolve({ id }),
    });
    const rs = await api("log-export/" + section + (id ? "/" + (ids.get(id) ?? id) : ""), opts);
    comparedResponses(ts, rs);
    const [a, b] = await Promise.all(
      [ts, rs].map(async (r) => {
        const text = await r.text();
        assert.equal(text.includes("sample-credential"), false);
        assert.equal(r.status, status, method + " " + path + " " + text.slice(0, 145));
        return JSON.parse(text);
      })
    );
    if (status === 201) {
      assert.match(b.destination.id, /^[a-f0-9-]{36}$/);
      ids.set(a.destination.id, b.destination.id);
    }
    try {
      assert.deepEqual(b, normalize(a, b));
    } catch (e) {
      console.error("log export", method, path, checks);
      throw e;
    }
    checks++;
    return a;
  }
  const get = (path) => both("GET", path);
  const add = (data, status = 201) => both("POST", "destinations", data, status);
  await get("types");
  await get("status");
  await get("destinations");
  for (const method of ["GET", "PUT", "DELETE"])
    await both(method, "destinations/gone", method === "PUT" ? {} : undefined, 404);
  const bq = {
    type: "bigquery",
    name: "bq",
    config: {
      projectId: "project",
      datasetId: "logs",
      tableId: "table",
      serviceAccountJson: "sample-credential",
    },
  };
  const otlp = {
    type: "otlp-http",
    name: "traces",
    config: {
      endpoint: "http://localhost:4318/v1/traces",
      headers: { "X-Test": "sample-credential" },
      requestHeaderAllowlist: "X-Project, X-Trace-*, x-project",
      paths: "/v1/responses, /v1/messages",
    },
  };
  for (const bad of [
    {},
    null,
    { name: "invalid", type: "unknown" },
    { type: "bigquery", name: "missing" },
    { ...bq, batchSize: 0, enabled: "bad" },
    { ...bq, config: { ...bq.config, datasetId: "bad-name", tableId: "x.y" } },
    { ...otlp, maxBodyBytes: 0, maxRowsPerRun: -1 },
    ...[
      { endpoint: "not a URL" },
      { endpoint: "https://user@host.invalid" },
      { endpoint: "http://169.254.169.254" },
      { headers: "Host: invalid" },
      { headers: "test" },
      { identitySalt: "ab" },
      { requestHeaderAllowlist: "*" },
      { timeoutMs: 0 },
      { identity: "bad" },
    ].map((patch) => ({ ...otlp, config: { ...otlp.config, ...patch } })),
  ])
    await add(bad, 400);
  function call(i) {
    for (const db of dbs)
      db.prepare("INSERT INTO call_logs(id,timestamp) VALUES(?,datetime('now'))").run(
        "export-fixture-" + i
      );
  }
  call(1);
  const first = (await add(bq)).destination;
  assert.equal(first.config.serviceAccountJson, "__stored__");
  assert(first.pending > 0);
  const second = (await add({ ...otlp, startFromCurrentPosition: true })).destination;
  assert.equal(second.pending, 0);
  assert.equal(second.config.headers, "__stored__");
  assert.equal(second.config.identitySalt, "__stored__");
  call(2);
  await get("status");
  await get("destinations");
  for (const dest of [first, second]) {
    const path = "destinations/" + dest.id;
    const stored = () =>
      JSON.parse(
        dbs[0]
          .prepare("SELECT config FROM log_export_destinations WHERE id=?")
          .get(ids.get(dest.id)).config
      );
    const secret = dest === first ? "serviceAccountJson" : "headers";
    const before = stored();
    assert.match(before[secret], /^enc:v1:/);
    assert.match(decrypt(before[secret]), /sample-credential/);
    await get(path);
    await both("PUT", path, { enabled: true, includeBodies: true, batchSize: 55, name: "edited" });
    await both("PUT", path, { config: dest.config });
    assert.equal(decrypt(stored()[secret]), decrypt(before[secret]));
    if (dest === second) assert.equal(decrypt(stored().identitySalt), decrypt(before.identitySalt));
    await both("PUT", path, { config: {} }, 400);
    await both("PUT", path, { batchSize: 10001 }, 400);
    await get(path);
    await both("DELETE", path);
    await both("GET", path, undefined, 404);
  }
  for (const db of dbs) db.exec("DELETE FROM call_logs WHERE id LIKE 'export-fixture-%'");
  await get("status");
  console.log(checks + " paired log export responses, encrypted storage and cursor backlog passed");
}
