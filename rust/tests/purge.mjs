import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
// Exercise every purge against fresh, isolated SQLite databases and log directories.
import assert from "node:assert/strict";
import { mkdir, readFile, symlink, writeFile } from "node:fs/promises";
import { join } from "node:path";

export async function checkPurge({ dbs, base, api, cookie, data, reference }) {
  const paths = [data, reference];
  let count = 0;
  async function both(kind, expected) {
    const path = "settings/purge-" + kind;
    const { POST } = await import("../../src/app/api/" + path + "/route.ts");
    const options = { method: "POST", headers: { cookie } };
    assert.equal((await api(path, { method: "POST" })).status, 401);
    const ts = await POST(new Request(base + "/api/" + path, options));
    const rust = await api(path, options);
    comparedResponses(ts, rust);
    for (const reply of [ts, rust]) {
      assert.equal(reply.status, 200, kind);
      assert.deepEqual(await reply.json(), expected, kind + (reply === ts ? " ts" : " rust"));
    }
    count++;
  }
  async function seed() {
    for (const [i, db] of dbs.entries()) {
      db.exec(`INSERT INTO call_logs(id,timestamp,artifact_relpath) VALUES
        ('gone','2000-01-01T00:00:00.000Z','day/gone.json'),
        ('fresh',strftime('%Y-%m-%dT%H:%M:%fZ','now'),'day/fresh.json');
        INSERT INTO request_detail_logs(id,timestamp) VALUES ('detail',datetime('now'));`);
      const dir = join(paths[i], "call_logs", "day");
      await mkdir(dir, { recursive: true });
      for (const name of ["gone.json", "fresh.json", "note.txt"])
        await writeFile(join(dir, name), "{}");
    }
  }
  // Finish the TS module’s startup rotation before inserting expired fixtures.
  await import("../../src/app/api/settings/purge-logs/route.ts");
  await seed();
  for (const db of dbs)
    db.exec(
      "INSERT INTO quota_snapshots(provider,connection_id,window_key) VALUES('fixture','a','b')"
    );
  await both("logs", { deleted: 1, deletedArtifacts: 1 });
  for (const dir of paths) {
    await assert.rejects(readFile(join(dir, "call_logs/day/gone.json")), { code: "ENOENT" });
    assert.equal(await readFile(join(dir, "call_logs/day/fresh.json"), "utf8"), "{}");
  }
  await both("quota-snapshots", { deleted: 1, errors: 0 });
  await both("quota-snapshots", { deleted: 0, errors: 0 });
  await both("detailed-logs", { deleted: 1, errors: 0 });
  await both("call-logs", { deleted: 1, deletedArtifacts: 1, errors: 0 });
  await seed();
  await both("request-history", {
    deleted: 2,
    deletedArtifacts: 2,
    deletedDetailedLogs: 1,
    errors: 0,
  });
  await both("request-history", {
    deleted: 0,
    deletedArtifacts: 0,
    deletedDetailedLogs: 0,
    errors: 0,
  });
  const resetPath = "settings/purge-usage-history";
  const { POST } = await import("../../src/app/api/settings/purge-usage-history/route.ts");
  assert.equal((await api(resetPath, { method: "POST", body: '{"period":"all"}' })).status, 401);
  async function reset(body, status) {
    const options = {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      body,
    };
    const ts = await POST(new Request(base + "/api/" + resetPath, options));
    const rust = await api(resetPath, options);
    const a = await ts.json(),
      b = await rust.json();
    assert.equal(ts.status, status, JSON.stringify(a));
    assert.equal(rust.status, status, JSON.stringify(b));
    comparedResponses(ts, rust);
    assert.deepEqual(b, a);
    count++;
    return a;
  }
  await seed();
  for (const db of dbs) {
    db.exec(`INSERT INTO usage_history(timestamp) VALUES ('2000-01-01T00:00:00.000Z'),(strftime('%Y-%m-%dT%H:%M:%fZ','now'));
      INSERT INTO compression_run_telemetry(timestamp,tokens_before,tokens_after) VALUES(1234,3,2),(unixepoch()*1000,4,1);`);
  }
  for (const raw of ["{", "null", "[]", "{}", '{"period":"everything"}', '{"period":42}'])
    await reset(raw, 400);
  for (const period of ["5m", "1h", "3h", "6h", "12h", "1d", "7d", "30d", "all"]) {
    const row = await reset(JSON.stringify({ period }), 200);
    const expected = ["5m", "all"].includes(period) ? 1 : 0;
    assert.equal(row.deletedUsageHistory, expected);
    assert.equal(row.deletedCallLogs, expected);
    assert.equal(row.deletedCallLogArtifacts, expected);
    assert.equal(row.deletedCompressionRunTelemetry, expected);
    assert.equal(row.deletedRequestDetailLogs, period === "all" ? 1 : 0);
  }
  const other = join(data, "other");
  await mkdir(other);
  await writeFile(join(other, "keep.json"), "local");
  await mkdir(join(data, "call_logs"));
  await symlink(other, join(data, "call_logs/link"), "dir");
  dbs[0].exec(
    "INSERT INTO call_logs(id,timestamp,artifact_relpath) VALUES ('a','2000-01-01','link/keep.json'), ('b','2000-01-01','../other/keep.json')"
  );
  for (const kind of ["logs", "request-history"]) {
    const response = await api("settings/purge-" + kind, { method: "POST", headers: { cookie } });
    assert.equal(response.status, 200);
    assert.equal((await response.json()).deletedArtifacts, 0);
    assert.equal(await readFile(join(other, "keep.json"), "utf8"), "local");
  }
  console.log(count + " paired purge checks, isolation and artifact safety passed");
}
