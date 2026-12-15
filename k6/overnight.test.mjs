// Exercise the overnight controls without starting an hours-long profile.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtemp, mkdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { finances, overnightPlan, resourceTrend } from "./overnight.mjs";

test("only an explicit 2h to 6h selection enables the overnight run", () => {
  assert.equal(overnightPlan(["endurance"]), null);
  assert.deepEqual(overnightPlan(["overnight-pilot"]), { windows: 2, seconds: 5 });
  for (let n = 2; n <= 6; n++)
    assert.deepEqual(overnightPlan(["overnight", n + "h"]), { windows: n * 60, seconds: 60 });
  for (const args of [[], ["1h"], ["7h"], ["6"], ["6h", "extra"]])
    assert.throws(() => overnightPlan(["overnight", ...args]));
  assert.throws(() => overnightPlan(["overnight-pilot", "6h"]));
});

test("resource trend compares disjoint groups and includes intermediate peaks", () => {
  const rows = Array.from({ length: 11 }, (_, i) => ({
    resources: {
      cpuPct: i,
      meanMiB: i + 4,
      fds: i + 10,
      sqliteMiB: i * 2,
      peakFds: i === 5 ? 80 : 50,
      peakMiB: 52,
    },
  }));
  assert.equal(resourceTrend(rows.slice(0, 1)), null);
  const trend = resourceTrend(rows);
  assert.deepEqual(trend.fds, { first: 12, last: 18, delta: 6 });
  assert.equal(trend.peakFds, 80);
  assert.equal(trend.sqliteMiB.delta, 12);
});

test("reconciliation rejects missing and offsetting charges", async () => {
  const home = await mkdtemp(join(tmpdir(), "omni-cost-check-"));
  await mkdir(join(home, "data"));
  const db = new DatabaseSync(join(home, "data/storage.sqlite"));
  try {
    db.exec(
      "CREATE TABLE native_cost(cost REAL); INSERT INTO native_cost VALUES(0.00005),(0.00005);" +
        "CREATE TABLE native_route_events AS SELECT * FROM native_cost;" +
        "CREATE TABLE domain_cost_history AS SELECT * FROM native_cost;" +
        "CREATE TABLE request_cost_ledger AS SELECT cost AS amount_usd FROM native_cost;"
    );
    assert.deepEqual(await finances(home, 2), { hits: 2, microUsd: 100 });
    db.exec("UPDATE request_cost_ledger SET amount_usd=CASE rowid WHEN 1 THEN 0 ELSE 0.0001 END");
    await assert.rejects(finances(home, 2), /minimum charge/);
    db.exec("DELETE FROM native_cost WHERE rowid=1");
    await assert.rejects(finances(home, 2), /native_cost rows/);
  } finally {
    db.close();
    await rm(home, { recursive: true, force: true });
  }
});
