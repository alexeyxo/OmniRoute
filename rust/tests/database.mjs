import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { join, resolve } from "node:path";
import { readdir } from "node:fs/promises";

export async function checkDatabase({ base, api, cookie, data, reference }) {
  const path = "settings/database";
  let checks = 0;
  const date = (v) => assert(Number.isFinite(Date.parse(v)), v);
  async function both(route = path, method = "GET", body, status = 200) {
    const options = {
      method,
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify(body),
    };
    const handlers = await import("../../src/app/api/" + route + "/route.ts");
    const want = await handlers[method](new Request(base + "/api/" + route, options));
    const got = await api(route, options);
    comparedResponses(want, got);
    const pair = [await want.json(), await got.json()];
    for (const [i, response] of [want, got].entries()) {
      assert.equal(
        response.status,
        status,
        route +
          " " +
          method +
          " " +
          (i ? "Rust" : "TS") +
          " " +
          JSON.stringify(pair[i]).slice(0, 160)
      );
    }
    checks++;
    return pair;
  }
  async function settings(method = "GET", body, status = 200) {
    const pair = await both(path, method, body, status);
    if (status === 200) {
      for (const [i, value] of pair.entries()) {
        const { stats, location } = value;
        assert.equal(
          resolve(location.databasePath),
          resolve(i ? data : reference, "storage.sqlite")
        );
        assert.equal(resolve(location.dataDir), resolve(i ? data : reference));
        assert(location.schemaVersion > 0 && location.walSizeBytes >= 0);
        assert(stats.pageCount > 0 && stats.freelistCount >= 0);
        assert.equal(stats.databaseSizeBytes, stats.pageCount * value.optimization.pageSize);
        for (const k of ["pageCount", "databaseSizeBytes", "freelistCount", "lastReclaimedPages"])
          delete stats[k];
        for (const k of ["lastIntegrityCheckAt", "lastVacuumAt"])
          if (stats[k] !== null) {
            date(stats[k]);
            stats[k] = "time";
          }
        delete value.location;
      }
    }
    assert.deepEqual(pair[1], pair[0]);
    return pair[1];
  }
  assert.equal((await api(path)).status, 401);
  await settings();
  for (const input of [
    { unknown: true },
    { logs: { ringBufferSize: 99 } },
    { optimization: { cacheSize: 0 } },
    { cache: { semanticCacheEnabled: "no" } },
    { backup: { autoBackupFrequency: "sometimes" } },
    { retention: { callLogs: 0 } },
    { aggregation: { granularity: "monthly" } },
  ])
    await settings("PATCH", input, 400);
  // Earlier template writes can already have produced routine backups.
  const dir = join(data, "backups");
  const existing = new Set(
    await readdir(dir).catch((e) => {
      if (e.code === "ENOENT") return [];
      throw e;
    })
  );
  const logs = await settings("PATCH", {
    logs: { callLogPipelineEnabled: true, maxDetailSizeKb: 70, ignored: true },
    backup: { keepLastNBackups: 2 },
    retention: { callLogs: 11 },
  });
  assert.equal(logs.logs.maxDetailSizeKb, 70);
  assert.equal(logs.logs.ignored, undefined);
  const before = (await readdir(dir)).filter((f) => f.startsWith("pre-write-") && !existing.has(f));
  assert.equal(before.length, 1, before.join(","));
  const copy = new DatabaseSync(join(dir, before[0]), { readOnly: true });
  try {
    assert.equal(copy.prepare("PRAGMA quick_check").get().quick_check, "ok");
    assert.equal(
      copy
        .prepare(
          "SELECT value FROM key_value WHERE namespace='databaseSettings' AND key='logs.maxDetailSizeKb'"
        )
        .get(),
      undefined
    );
  } finally {
    copy.close();
  }
  const changed = await settings("PUT", {
    optimization: { scheduledVacuum: "never", cacheSize: 32768 },
    cache: { semanticCacheEnabled: false },
  });
  assert.equal(changed.logs.maxDetailSizeKb, 70);
  assert.equal(changed.optimization.cacheSize, 32768);
  assert.equal((await settings()).cache.semanticCacheEnabled, false);
  const persisted = await (await api("storage/health", { headers: { cookie } })).json();
  assert.equal(persisted.retentionDays.call, 11);
  for (const method of ["GET", "POST"]) {
    const pair = await both("db/health", method);
    for (const [i, v] of pair.entries()) {
      assert.equal(v.driver.name, i ? "rusqlite" : "better-sqlite3");
      assert.equal(v.isHealthy, true, JSON.stringify(v));
      assert.equal(v.autoRepair, method === "POST");
      date(v.checkedAt);
      v.driver.name = "sqlite";
      v.checkedAt = "time";
    }
    assert.deepEqual(pair[1], pair[0]);
  }
  for (const v of await both(path + "/integrity-check", "POST")) {
    assert.equal(v.integrityCheck, "ok");
    date(v.lastIntegrityCheckAt);
  }
  const fresh = await settings();
  assert.equal(fresh.stats.integrityCheck, "ok");
  assert.equal(fresh.stats.lastIntegrityCheckAt, "time");
  const stats = await both(path + "/refresh-stats", "POST");
  for (const v of stats) {
    assert.equal(v.success, true);
    assert.equal(v.stats.cacheSize, -32768);
    assert.equal(v.stats.totalSize, v.stats.pageSize * v.stats.pageCount);
    assert(v.stats.tables.some((t) => t.name === "provider_connections" && t.rowCount > 0));
    assert(v.stats.indexes.some((t) => t.tableName === "provider_connections"));
  }
  for (const v of await both(path + "/vacuum", "POST")) {
    assert(v.success && v.duration >= 0);
    assert.equal(v.message, "VACUUM completed in " + v.duration + "ms");
  }
  for (const { state } of await both(path + "/vacuum")) {
    assert.equal(state.isRunning, false);
    assert.equal(state.enabled, false);
    assert.equal(state.nextRunAt, null);
    assert(state.lastRunAt > 0 && state.lastDurationMs >= 0);
    assert.equal(state.lastError, null);
  }
  await settings("PATCH", { optimization: { scheduledVacuum: "daily", vacuumHour: 4 } });
  assert.equal((await readdir(dir)).filter((f) => f.startsWith("pre-write-")).length, 2);
  const scheduling = await both(path + "/vacuum");
  for (const { state } of scheduling) {
    assert.equal(state.enabled, true);
    assert.equal(state.intervalMs, 86400000);
    assert(state.nextRunAt > Date.now());
    assert.equal(new Date(state.nextRunAt).getHours(), 4);
  }
  assert.equal(scheduling[0].state.nextRunAt, scheduling[1].state.nextRunAt);
  console.log(checks, "database settings, snapshots, diagnostics and vacuum checks passed");
}
