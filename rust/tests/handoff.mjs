import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

export async function check({ request, data, cookie, root, provider, connection }) {
  const db = new DatabaseSync(join(data, "storage.sqlite"));
  try {
    const combo = await request("/api/combos", {
      name: "fixture-relay",
      strategy: "context-relay",
      models: ["test/relay"],
      config: { handoffProviders: ["test"] },
    });
    const row = () =>
      db.prepare("SELECT * FROM context_handoffs WHERE combo_name=?").get(combo.name);
    const call = async (session) => {
      const res = await fetch(root + "/v1/chat/completions", {
        method: "POST",
        headers: { cookie, "content-type": "application/json", "x-session-id": session },
        body: JSON.stringify({
          model: combo.name,
          messages: [{ role: "user", content: "continue" }],
        }),
      });
      assert.equal(res.status, 200);
      return (await res.json()).choices[0].message.content;
    };
    db.prepare(
      "INSERT INTO quota_snapshots(provider,connection_id,window_key,remaining_percentage) VALUES(?,?,'test',12)"
    ).run(provider, connection);
    assert.equal(await call("relay-a"), "fresh");
    for (let i = 0; i < 100 && !row(); i++) await delay(50);
    assert.match(row()?.summary ?? "", /^enc:v1:/);
    assert.notEqual(row().session_id, "relay-a");
    assert.equal(await call("relay-a"), "fresh");
    const other = await request("/api/providers", {
      provider,
      name: "Relay second",
      apiKey: "relay-only",
    });
    const active = (isActive) => request("/api/providers/" + connection, { isActive }, true, "PUT");
    await active(false);
    assert.equal(await call("relay-b"), "fresh");
    assert.equal(await call("relay-a"), "resumed");
    for (let i = 0; i < 100 && row(); i++) await delay(20);
    assert.equal(row(), undefined);
    assert.equal(await call("relay-a"), "fresh");
    await active(true);
    await request("/api/providers/" + other.connection.id, undefined, true, "DELETE");
    await request("/api/combos/" + combo.id, undefined, true, "DELETE");
    db.prepare("DELETE FROM quota_snapshots WHERE connection_id=? AND window_key='test'").run(
      connection
    );
    console.log("Context relay, encryption, caller isolation and one-time consumption passed");
  } finally {
    db.close();
  }
}
