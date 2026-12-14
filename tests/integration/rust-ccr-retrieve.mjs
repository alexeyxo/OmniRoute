import { comparedResponses, nativeRequest } from "./rust-evidence.mjs";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";

export async function checkRetrieve({ base, cookie, jwt, data }) {
  const { POST } = await import("../../src/app/api/compression/retrieve/route.ts");
  const path = base + "/api/compression/retrieve";
  let checks = 0;
  async function compare(body, status = 200) {
    const req = (cookie) =>
      new Request(path, {
        method: "POST",
        headers: { cookie, "content-type": "application/json" },
        body: typeof body === "string" ? body : JSON.stringify(body),
      });
    const ts = await POST(req("auth_token=" + jwt));
    const rust = await nativeRequest(req(cookie));
    const expected = await ts.json();
    const actual = await rust.json();
    const label = "CCR #" + ++checks + " " + JSON.stringify(body).slice(0, 108);
    assert.equal(ts.status, status, label);
    assert.equal(rust.status, status, label);
    comparedResponses(ts, rust);
    assert.deepEqual(actual, expected, label);
    return actual;
  }
  assert.equal((await fetch(path, { method: "POST", body: "{}" })).status, 401);
  const hash = "ccr-fixture";
  for (const invalid of [
    "{",
    null,
    [],
    {},
    { hash: "short" },
    { hash: "x".repeat(65) },
    { hash, n: 0 },
    { hash, n: 1.2 },
    { hash, n: 10001 },
    { hash, start: -2, end: 0, unique: "1", mode: "bad" },
    { hash: "🎉".repeat(3) },
    { hash, pattern: "🎉".repeat(513) },
    { hash, n: null, mode: null },
  ])
    await compare(invalid, 400);
  assert.deepEqual(await compare({ hash }), { found: false });
  const text = "first\r\nПривет 🎉\nerror: 12\nerror: 12\nerror: 25\nlast\n";
  // Use the same SQLite driver and handle as the TypeScript application.
  // Closing a second driver's handle can release process-wide WAL locks.
  const { getDbInstance } = await import("../../src/lib/db/core.ts");
  const nativeDb = new DatabaseSync(join(data, "storage.sqlite"));
  const dbs = [nativeDb, getDbInstance()];
  try {
    for (const db of dbs) {
      const add = db.prepare(
        "INSERT INTO ccr_blocks(principal_id,hash,content,bytes,chars,lines,created_at,last_accessed_at,expires_at) VALUES (?,?,?,?,?,?,1,1,?)"
      );
      for (const [principal, id, block, expires = Date.now() + 600000] of [
        ["__anon__", hash, text],
        ["owner", hash, "private"],
        ["owner", "private-id", "private"],
        ["__anon__", "expired", "expired", 2],
        ["__anon__", "many-lines", "hello\n".repeat(1002)],
      ])
        add.run(
          principal,
          id,
          block,
          Buffer.byteLength(block),
          block.length,
          block.split("\n").length,
          expires
        );
    }
    assert.deepEqual(await compare({ hash: "private-id", principalId: "owner" }), { found: false });
    assert.deepEqual(await compare({ hash: "expired" }), { found: false });
    assert.deepEqual(await compare({ hash, principalId: "owner" }), { found: true, block: text });
    for (const db of dbs) {
      const row = db.prepare(
        "SELECT last_accessed_at FROM ccr_blocks WHERE hash=? AND principal_id=?"
      );
      assert.equal(row.get("expired", "__anon__"), undefined);
      assert(row.get(hash, "__anon__").last_accessed_at > 1);
      assert.equal(row.get(hash, "owner").last_accessed_at, 1);
      db.prepare("DELETE FROM ccr_blocks WHERE hash=? AND principal_id='__anon__'").run(hash);
    }
    // The first successful read rehydrates the process cache, even across deletion of the disk copy.
    for (const args of [
      { mode: "full" },
      { mode: "head", n: 2 },
      { mode: "tail", n: 3 },
      { mode: "head" },
      { mode: "tail" },
      { mode: "stats" },
      { mode: "lines", start: 2, end: 4 },
      { mode: "lines", start: 7, end: 3 },
      { mode: "lines", start: 2 },
      { mode: "lines", start: 10, end: 11 },
      { mode: "lines", start: 1, end: 99999 },
    ]) {
      const result = await compare({ hash, ...args });
      assert(result.found);
    }
    for (const pattern of [
      undefined,
      "",
      "^error",
      "^error: [0-9]+$",
      "🎉",
      "^(first|last)",
      "error(?=:)",
      "(x+)+",
      "a+b*",
      "[",
      "[+*]",
      "a{1,}b+",
      "missing",
    ]) {
      await compare({ hash, mode: "grep", pattern, unique: true });
    }
    await compare({ hash, mode: "grep", pattern: "🎉".repeat(257) });
    await compare({ hash, mode: "grep", pattern: "error" });
    for (const unique of [true, false])
      await compare({ hash: "many-lines", mode: "grep", pattern: "hello", unique });
  } finally {
    nativeDb.close();
  }
  console.log(checks + " paired CCR retrieval checks passed");
}
