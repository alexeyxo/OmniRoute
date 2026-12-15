// A second SQLite connection owns the WAL write lock. A queued HTTP write
// must wait, while authenticated GETs still see the last committed revision.
import assert from "node:assert/strict";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as delay } from "node:timers/promises";
import { start, shutdown } from "./rust-server-fixture.mjs";

let db;
try {
  const send = await start(true, [], {
    setup: (env) => {
      env.OMNIROUTE_SQLITE_READERS = "4";
    },
  });
  db = new DatabaseSync(join(send.home, "data/storage.sqlite"));
  assert.equal(db.prepare("PRAGMA journal_mode").get().journal_mode, "wal");
  db.exec(`INSERT INTO cloud_agent_tasks(id,provider_id,prompt,source,status)
    VALUES('blocked-delete','fixture','local','test','completed')`);
  const set = db.prepare(
    "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('settings',?,?)"
  );
  set.run("oidcClientSecret", JSON.stringify("fixture-only"));
  async function revision() {
    const reply = await send("/api/settings", "GET");
    assert.equal(reply.status, 200);
    assert(Number.isInteger(reply.value.settingsRevision));
    assert.equal(reply.value.oidcClientSecret, "********");
    assert(!Object.hasOwn(reply.value, "password"));
    assert(!Object.hasOwn(reply.value, "revokedDashboardSessions"));
    return reply.value.settingsRevision;
  }
  const before = await revision();
  db.exec("BEGIN IMMEDIATE");
  set.run("_settingsRevision", String(before + 1));
  let finished = false;
  const write = send("/api/v1/agents/tasks/blocked-delete", "DELETE").finally(() => {
    finished = true;
  });
  try {
    await delay(150);
    const reads = await Promise.all(Array.from({ length: 32 }, revision));
    assert.deepEqual(reads, Array(32).fill(before));
    assert.equal(finished, false, "Reads must finish while the writer is still blocked");
  } finally {
    db.exec("COMMIT");
    assert.equal((await write).status, 200);
  }
  assert.equal(
    db.prepare("SELECT id FROM cloud_agent_tasks WHERE id='blocked-delete'").get(),
    undefined
  );
  assert.deepEqual(
    await Promise.all(Array.from({ length: 32 }, revision)),
    Array(32).fill(before + 1)
  );
  const response = await fetch(send.base + "/api/settings", { headers: { cookie: send.cookie } });
  assert.equal(response.headers.get("etag"), String(before + 1));
  assert.equal((await response.json()).settingsRevision, before + 1);
  assert.equal((await send("/api/settings", "GET", undefined, { cookie: "" })).status, 401);
  set.run("sessionsValidAfter", String(Math.ceil(Date.now() / 1000) + 60));
  assert.equal((await send("/api/settings", "GET")).status, 401);
  console.log(
    "32 reads under a WAL write lock, blocked mutation and 32 fresh reads after commit passed"
  );
} finally {
  db?.close();
  await shutdown();
}
