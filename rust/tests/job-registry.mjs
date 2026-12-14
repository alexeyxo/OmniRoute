import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";
export async function checkJobRegistry({ api, base, cookie, dbs }) {
  const { getJobRegistry } = await import("../../src/lib/jobRegistry/index.ts");
  const registry = getJobRegistry();
  const { registerBudgetResetJob } = await import("../../src/lib/jobs/budgetResetJob.ts");
  const { registerTokenHealthCheck } = await import("../../src/lib/jobs/tokenHealthCheckJob.ts");
  registerBudgetResetJob(registry);
  registerTokenHealthCheck(registry);
  const headers = { cookie };
  let pairs = 0;
  async function both(id, action) {
    const path = "jobs/" + id + "/" + action;
    const method = action === "runs" ? "GET" : "POST";
    const handler = await import("../../src/app/api/jobs/[id]/" + action + "/route.ts");
    const ts = await handler[method](new Request(base + "/api/" + path, { method, headers }), {
      params: Promise.resolve({ id }),
    });
    const rs = await api(path, { method, headers });
    const expected = await ts.json();
    const actual = await rs.json();
    assert.equal(rs.status, ts.status, path + JSON.stringify(actual));
    comparedResponses(ts, rs);
    assert.deepEqual(actual, expected);
    pairs++;
    return actual.data;
  }
  async function list() {
    const r = await api("jobs", { headers });
    const parsed = await r.json();
    assert.equal(r.status, 200, JSON.stringify(parsed));
    return parsed.data;
  }
  try {
    assert.equal(
      (await api("jobs", { headers: { ...headers, "x-forwarded-for": "192.0.2.50" } })).status,
      403
    );
    assert.equal((await api("jobs")).status, 401);
    const { GET } = await import("../../src/app/api/jobs/route.ts");
    const project = ({ createdAt, updatedAt, lastRun, ...job }) => {
      assert(Number.isFinite(Date.parse(createdAt)) && Number.isFinite(Date.parse(updatedAt)));
      assert(lastRun === null || lastRun.jobId === job.id);
      return job;
    };
    assert.deepEqual((await list()).map(project), (await (await GET()).json()).data.map(project));
    for (const action of ["enable", "disable", "runs", "run-now"]) await both("absent", action);
    await both("warmup", "run-now");
    await both("log_export", "runs");
    await both("log_export", "disable");
    assert.deepEqual(await both("log_export", "run-now"), { started: false, reason: "disabled" });
    const status = async () => await (await api("log-export/status", { headers })).json();
    assert.equal((await status()).job.enabled, false);
    await both("log_export", "enable");
    assert.equal((await status()).job.enabled, true);
    assert.deepEqual(await both("log_export", "run-now"), { started: true });
    for (let i = 0; i < 100 && !(await status()).runs.length; i++) await delay(20);
    const run = (await status()).runs[0];
    assert.equal(run.status, "success");
    assert.equal(run.recordsAffected, 0);
    assert.equal(run.jobId, "log_export");
    assert.equal(run.errorMessage, null);
    assert.deepEqual((await list()).find((j) => j.id === "log_export").lastRun, run);
    assert.deepEqual((await (await api("jobs/log_export/runs", { headers })).json()).data, [run]);
    for (const db of dbs)
      assert.equal(db.prepare("SELECT enabled FROM jobs WHERE id='log_export'").get().enabled, 1);
    console.log(
      pairs +
        " paired job actions, registry definitions, local access, run history and dashboard status passed"
    );
  } finally {
    registry.stopAll();
  }
}
