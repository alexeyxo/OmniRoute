// Called only with the fresh, isolated Rust data directory from run.mjs.
import assert from "node:assert/strict";
import { join } from "node:path";

const size = 50000;
export async function seedHistory(home) {
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(join(home, "data", "storage.sqlite"));
  try {
    db.exec(`
      PRAGMA busy_timeout=5000;
      BEGIN IMMEDIATE;
      CREATE TEMP TABLE old AS
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<${size})
        SELECT 'expired-'||i AS id,'2020-01-01T01:00:00.000Z' AS t FROM n;
      INSERT INTO agentic_conversations
        SELECT id,NULL,id,1,id,1,t,t FROM old;
      INSERT INTO conversation_turn_nodes(id,conversation_id,role,content_hash,last_correlation_id,first_seen_at,last_seen_at)
        SELECT id,id,'user',hex(randomblob(32)),id,t,t FROM old;
      INSERT INTO call_logs(id,timestamp,correlation_id,request_body)
        SELECT id,t,id,hex(zeroblob(250)) FROM old;
      INSERT INTO native_route_events SELECT id,0.125,1 FROM old;
      INSERT INTO usage_history(provider,model,tokens_input,tokens_output,timestamp)
        SELECT 'local-fixture','expired',8,2,t FROM old;
      INSERT INTO native_cost SELECT id,0.125 FROM usage_history WHERE provider='local-fixture';
      COMMIT;
      PRAGMA wal_checkpoint(TRUNCATE);
    `);
  } finally {
    db.close();
  }
}

export async function verifyHistory(home, base, cookie) {
  const res = await fetch(base + "/api/settings/database?maintenance=1", { headers: { cookie } });
  assert.equal(res.status, 200);
  const {
    maintenance: { lastRun },
  } = await res.json();
  assert.ok(lastRun, "the scheduler must finish during this run");
  assert.deepEqual(lastRun.errors, []);
  for (const table of [
    "agentic_conversations",
    "conversation_turn_nodes",
    "usage_history",
    "call_logs",
  ])
    assert.equal(lastRun.rows[table], size, table);
  assert.ok(lastRun.liveBytesAfter < lastRun.liveBytesBefore);
  assert.ok(lastRun.reclaimedPages > 0);
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(join(home, "data", "storage.sqlite"), { readOnly: true });
  try {
    assert.equal(
      db.prepare("SELECT count(*) n FROM native_route_events WHERE call_id LIKE 'expired-%'").get()
        .n,
      0
    );
    const row = db
      .prepare(
        "SELECT sum(requests) n,sum(cost) usd FROM native_usage_rollup WHERE provider='local-fixture'"
      )
      .get();
    assert.equal(row.n, size);
    assert.equal(row.usd, size / 8);
    assert.equal(db.prepare("PRAGMA quick_check").get().quick_check, "ok");
    assert.deepEqual(db.prepare("PRAGMA foreign_key_check").all(), []);
  } finally {
    db.close();
  }
  return lastRun;
}
