// Exercise the real 30-second startup timer on independent disposable stores.
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { access, mkdir, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { start, shutdown } from "./rust-server-fixture.mjs";

const opened = [];
async function instance(settings = {}, env = {}) {
  const send = await start(true, [], { setup: (e) => Object.assign(e, env) });
  const file = join(send.home, "data/storage.sqlite");
  const db = new DatabaseSync(file);
  opened.push(db);
  db.exec("PRAGMA busy_timeout=5000");
  for (const [key, value] of Object.entries(settings))
    db.prepare("INSERT OR REPLACE INTO key_value VALUES('databaseSettings',?,?)").run(
      key,
      JSON.stringify(value)
    );
  const get = async (path) => {
    const res = await send(path, "GET");
    assert.equal(res.status, 200, path + " " + JSON.stringify(res.value).slice(0, 180));
    return res.value;
  };
  const scalar = (sql) => Object.values(db.prepare(sql).get())[0];
  const status = async () => (await get("/api/settings/database?maintenance=1")).maintenance;
  const bytes = async () =>
    (await stat(file)).size + (await stat(file + "-wal").catch(() => ({ size: 0 }))).size;
  return { db, send, scalar, get, status, bytes, root: join(send.home, "data/call_logs") };
}

async function finished(server) {
  for (let i = 0; i < 250; i++) {
    if (
      server.scalar(
        "SELECT count(*) FROM key_value WHERE namespace='databaseSettings' AND key='cleanup.state'"
      )
    )
      return (await server.status()).lastRun;
    await delay(250);
  }
  assert.fail("maintenance did not complete");
}

const seed = `
  INSERT INTO teams(id,name,created_at,updated_at) VALUES('alpha','Alpha',datetime('now'),datetime('now'));
  WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<700)
  INSERT INTO usage_history(provider,model,api_key_id,api_key_name,billing_team_id,success,tokens_input,tokens_output,tokens_cache_read,provider_cost_usd,calculated_cost_usd,timestamp)
    SELECT 'test','m','k','Key','alpha',i%2,5,3,1,0.125,0.25,'2020-01-01T'||CASE WHEN i<401 THEN '01' ELSE '02' END||':20:00.000Z' FROM seq;
  INSERT INTO native_cost SELECT id,0.125 FROM usage_history;
`;
try {
  const active = await instance({
    "aggregation.enabled": true,
    "aggregation.rawDataRetentionDays": 1,
    "aggregation.granularity": "hourly",
  });
  const off = await instance({ "retention.autoCleanupEnabled": false });
  const failure = await instance();
  const pressure = await instance({}, { OMNIROUTE_DB_MAX_MIB: "6" });
  const limited = await instance({}, { CALL_LOGS_TABLE_MAX_ROWS: "3" });
  const { db, scalar, get, root } = active;
  await mkdir(join(root, "day"), { recursive: true });
  for (const file of ["removed", "retained", "shared"])
    await writeFile(join(root, "day", file + ".json"), "{}");
  db.exec(
    seed +
      `
    INSERT INTO api_keys(id,name,key,created_at) VALUES('live','test',hex(randomblob(16)),datetime('now'));
    INSERT INTO api_key_token_limits(id,api_key_id,scope_type,metric,token_limit) VALUES('limit','live','global','input',200);
    INSERT INTO usage_history(provider,model,api_key_id,tokens_input,timestamp) VALUES('test','m','live',11,strftime('%Y-%m-%dT00:00:00Z','now','-3 days'));
    INSERT INTO native_cost VALUES(last_insert_rowid(),0.5);
    INSERT INTO domain_cost_history(api_key_id,cost,timestamp) VALUES('live',0.5,unixepoch('now','-3 days')*1000),('old',2,unixepoch('2020-01-01')*1000);
    INSERT INTO agentic_conversations VALUES
      ('current',NULL,'x',1,'x',1,'2020-01-01',datetime('now')),
      ('old',NULL,'x',1,'x',1,'2020-01-01','2020-01-01'),
      ('resumed',NULL,'x',1,'x',1,'2020-01-01','2020-01-01');
    INSERT INTO conversation_turn_nodes(id,conversation_id,role,last_correlation_id,first_seen_at,last_seen_at) VALUES
      ('1','current','user','live','2020-01-01','2020-01-01'),
      ('2','old','user','stale','2020-01-01','2020-01-01'),
      ('3','resumed','user',NULL,'2020-01-01','2020-01-01'),
      ('4','resumed','assistant',NULL,'2020-01-01',datetime('now'));
    INSERT INTO call_logs(id,timestamp,correlation_id,artifact_relpath) VALUES
      ('1','2020-01-01','live','day/retained.json'),('2','2020-01-01','stale','day/removed.json'),
      ('3','2020-01-01',NULL,'day/shared.json'),('4',datetime('now'),NULL,'day/shared.json');
    INSERT INTO native_route_events VALUES('2',0.1,1);
    INSERT INTO quota_snapshots(provider,connection_id,window_key,created_at) VALUES('p','k','w','2020-01-01'),('p','k','w',datetime('now'));
    WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<12000)
    INSERT INTO call_logs(id,timestamp,request_body) SELECT 'x'||i,'2020-01-01',hex(zeroblob(400)) FROM seq;
    PRAGMA wal_checkpoint(TRUNCATE);
  `
  );
  const batchData = `
    INSERT INTO files(id,bytes,created_at,filename,purpose,content,expires_at) VALUES
      ('keep',1,1,'keep','batch',x'01',NULL), ('drop',1,1,'drop','batch',x'01',NULL), ('expired',1,1,'expired','batch',x'01',1);
    INSERT INTO batches(id,endpoint,completion_window,status,input_file_id,output_file_id,created_at)
      VALUES('old','/v1/chat/completions','24h','completed','keep','drop',1),
      ('new','/v1/chat/completions','24h','failed','keep',NULL,unixepoch());
    INSERT INTO batch_item_checkpoints(batch_id,line_number,status,created_at,updated_at) VALUES('old',1,'completed',1,1);
  `;
  db.exec(batchData);
  db.exec(`INSERT OR REPLACE INTO key_value VALUES('feature_flags','BATCH_AND_FILE_AUTO_CLEANUP_ENABLED','true');
    INSERT INTO quota_consumption(api_key_id,dimension_key,bucket_index,consumed,updated_at) VALUES('live','daily',1,4,unixepoch()*1000),('old','daily',1,4,1000);
    INSERT INTO quota_percent_ledger VALUES('pool','conn','week',1,0,0,NULL,0,'{}',unixepoch()*1000);
    INSERT INTO quota_percent_ledger_tokens VALUES('pool','conn','k',2,1000),('old','conn','k',2,1000);`);
  limited.db.exec(batchData);
  off.db.exec(seed);
  failure.db.exec(
    seed +
      `CREATE TRIGGER deny BEFORE INSERT ON daily_usage_summary BEGIN SELECT RAISE(ABORT,'test rollback'); END;`
  );
  pressure.db.exec(`WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<4000)
    INSERT INTO call_logs(id,timestamp,request_body) SELECT 'x'||i,datetime('now'),hex(zeroblob(1024)) FROM seq;`);
  limited.db.exec(`WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<10)
    INSERT INTO call_logs(id,timestamp) SELECT 'x'||i,datetime('now','-'||i||' hours') FROM seq;`);
  const analytics = () => get("/api/usage/analytics?range=all");
  const team = () => get("/api/teams/alpha/usage");
  const before = await analytics(),
    original = await team(),
    bytesBefore = await active.bytes();
  assert.equal(before.summary.requests, 701);
  assert.equal(original.report.summary.requests, 700);
  const [run, failed, capped, trimmed] = await Promise.all(
    [active, failure, pressure, limited].map(finished)
  );
  console.log({
    run,
    failed: failed.errors,
    capped,
    trimmed: trimmed.rows,
    bytesBefore,
    bytesAfter: await active.bytes(),
  });
  assert.deepEqual(run.errors, []);
  assert.deepEqual(failed.errors, ["usage_history"]);
  assert.equal(failure.scalar("SELECT count(*) FROM usage_history"), 700);
  for (const table of ["daily_usage_summary", "daily_team_usage_summary", "native_usage_rollup"])
    assert.equal(failure.scalar("SELECT count(*) FROM " + table), 0);
  assert.equal(off.scalar("SELECT count(*) FROM usage_history"), 700);
  assert.equal((await off.status()).lastRun, null);
  assert.equal(capped.liveBytesAfter <= 6 * 1024 ** 2, true);
  assert.equal(
    limited.scalar("SELECT group_concat(id) FROM (SELECT id FROM call_logs ORDER BY id)"),
    "x1,x2,x3"
  );
  assert.equal(limited.scalar("SELECT count(*) FROM batches"), 2);
  assert.equal(limited.scalar("SELECT count(*) FROM files WHERE content IS NOT NULL"), 3);
  assert.equal(scalar("SELECT count(*) FROM batches"), 1);
  assert.equal(scalar("SELECT count(*) FROM batch_item_checkpoints"), 0);
  assert.equal(scalar("SELECT group_concat(id) FROM files WHERE content IS NOT NULL"), "keep");
  assert.equal(scalar("SELECT group_concat(api_key_id) FROM quota_consumption"), "live");
  assert.equal(scalar("SELECT group_concat(pool_id) FROM quota_percent_ledger_tokens"), "pool");
  assert.equal(scalar("SELECT count(*) FROM usage_history"), 1);
  assert.equal(scalar("SELECT tokens_input FROM usage_history"), 11);
  assert.equal(scalar("SELECT sum(cost) FROM domain_cost_history"), 0.5);
  assert.equal(scalar("SELECT sum(total_requests) FROM daily_usage_summary"), 700);
  assert.equal(scalar("SELECT sum(total_cost) FROM daily_usage_summary"), 87.5);
  assert.equal(scalar("SELECT count(DISTINCT timestamp) FROM native_usage_rollup"), 2);
  assert.equal(scalar("SELECT count(*) FROM native_route_events"), 0);
  assert.equal(scalar("SELECT count(*) FROM conversation_turn_nodes"), 3);
  assert.equal(scalar("SELECT count(*) FROM agentic_conversations"), 2);
  assert.equal(scalar("SELECT count(*) FROM call_logs"), 2);
  assert.equal(scalar("SELECT count(*) FROM quota_snapshots"), 1);
  assert.equal(scalar("PRAGMA integrity_check"), "ok");
  assert.deepEqual(db.prepare("PRAGMA foreign_key_check").all(), []);
  await assert.rejects(access(join(root, "day/removed.json")), { code: "ENOENT" });
  for (const file of ["retained", "shared"]) await access(join(root, "day", file + ".json"));
  assert.deepEqual(await team(), original);
  assert.deepEqual(await analytics(), { ...before, hasUtcRollups: true });
  assert.ok(run.liveBytesAfter < run.liveBytesBefore);
  assert.ok(run.reclaimedPages > 0);
  assert.ok((await active.bytes()) < bytesBefore);
  const daily = await get("/api/usage/requests-by-provider-date?date=2020-01-01");
  assert.equal(daily.rows[0].requests, 700);
  assert.equal((await get("/api/settings/database")).maintenance, undefined);
  const { send } = active;
  const snapshot = await fetch(send.base + "/api/db-backups/export", {
    headers: { cookie: send.cookie },
  });
  assert.equal(snapshot.status, 200);
  const image = await snapshot.arrayBuffer();
  const reset = await send("/api/settings/purge-usage-history", "POST", { period: "all" });
  assert.equal(reset.status, 200);
  assert.equal((await analytics()).summary.requests, 0);
  assert.equal(scalar("SELECT count(*) FROM native_usage_rollup"), 0);
  const restore = await fetch(send.base + "/api/db-backups/import", {
    method: "POST",
    headers: { cookie: send.cookie, "content-type": "application/octet-stream" },
    body: image,
  });
  assert.equal(restore.status, 200);
  assert.deepEqual(await analytics(), { ...before, hasUtcRollups: true });
  assert.deepEqual(await team(), original);
  assert.equal(scalar("PRAGMA integrity_check"), "ok");
  console.log(
    "Archive, rollback, quotas, batch retention, expiry, vacuum and backup round trip passed"
  );
} finally {
  for (const db of opened) db.close();
  await shutdown();
}
