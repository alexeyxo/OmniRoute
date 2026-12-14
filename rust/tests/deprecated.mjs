import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";

export async function checkDeprecated({ base, api, cookie, data, refDb }) {
  const path = "providers/deprecated";
  const handlers = await import("../../src/app/api/providers/deprecated/route.ts");
  const local = new DatabaseSync(join(data, "storage.sqlite"));
  let checks = 0;
  async function both(body, code = 200) {
    const method = body === undefined ? "GET" : "POST";
    const options = {
      method,
      headers: { cookie, "content-type": "application/json" },
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const expected = await handlers[method](new Request(base + "/api/" + path, options));
    const actual = await api(path, options);
    const want = await expected.json(),
      got = await actual.json();
    assert.equal(expected.status, code, JSON.stringify(want));
    assert.equal(actual.status, code, JSON.stringify(got));
    comparedResponses(expected, actual);
    assert.deepEqual(got, want);
    checks++;
    return got;
  }
  try {
    for (const db of [local, refDb]) {
      db.exec(`
       INSERT INTO provider_connections(id,provider,auth_type,name,priority,created_at,updated_at) VALUES
       ('old1','gemini-cli','oauth','old account',1,datetime('now'),datetime('now')),
       ('old2','gemini-cli','oauth','older account',2,datetime('now'),datetime('now')),
       ('live','gemini','oauth','active',3,datetime('now'),datetime('now'));
       INSERT INTO quota_snapshots(provider,connection_id,window_key) VALUES ('gemini-cli','old1','week'),('gemini','live','week');
       INSERT INTO proxy_registry(id,name,type,host,port) VALUES ('fixture-proxy','test','http','127.0.0.1',9000);
       INSERT INTO proxy_assignments(proxy_id,scope,scope_id) VALUES ('fixture-proxy','account','old2'),('fixture-proxy','account','live');
       INSERT INTO key_value(namespace,key,value) VALUES ('lkgp','retired','{"connectionId":"old1"}'),('lkgp','keep','{"connectionId":"live"}');
     `);
      const combo = {
        id: "test-pins",
        name: "test-pins",
        models: [
          { model: "gemini/x", allowedConnectionIds: ["old1", "live"] },
          { model: "gemini/y", allowedConnectionIds: ["old2"] },
        ],
      };
      db.prepare(
        "INSERT INTO combos(id,name,data,created_at,updated_at) VALUES('test-pins','test-pins',?,datetime('now'),datetime('now'))"
      ).run(JSON.stringify(combo));
    }
    assert.equal((await api(path)).status, 401);
    assert.equal(
      (await api(path, { method: "POST", body: JSON.stringify({ provider: "gemini-cli" }) }))
        .status,
      401
    );
    const initial = await both();
    assert.equal(initial.leftovers[0].connectionIds.length, 2);
    for (const input of [
      "{",
      {},
      null,
      { provider: "" },
      { provider: "gemini" },
      { provider: "unknown" },
    ])
      await both(input, 400);
    assert.deepEqual(await both(), initial);
    assert.deepEqual(await both({ provider: "gemini-cli" }), { deleted: 2 });
    assert.deepEqual(await both({ provider: "gemini-cli" }), { deleted: 0 });
    assert.deepEqual(await both(), { leftovers: [] });
    for (const db of [local, refDb]) {
      for (const [table, column] of [
        ["quota_snapshots", "connection_id"],
        ["provider_connections", "id"],
        ["proxy_assignments", "scope_id"],
      ]) {
        const ids = db
          .prepare(
            "SELECT " +
              column +
              " AS id FROM " +
              table +
              " WHERE " +
              column +
              " IN ('old1','old2','live')"
          )
          .all();
        assert.deepEqual(
          ids.map((x) => x.id),
          ["live"],
          table
        );
      }
      assert.deepEqual(
        db
          .prepare("SELECT key FROM key_value WHERE namespace='lkgp' AND key IN ('keep','retired')")
          .all()
          .map((x) => x.key),
        ["keep"]
      );
      const combo = JSON.parse(
        db.prepare("SELECT data FROM combos WHERE id='test-pins'").get().data
      );
      assert.deepEqual(
        combo.models.map((m) => m.allowedConnectionIds),
        [["live"], ["old2"]]
      );
    }
    console.log(
      checks + " deprecated provider responses and cleanup side effects match TypeScript"
    );
  } finally {
    local.close();
  }
}
