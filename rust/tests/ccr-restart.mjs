import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { randomBytes } from "node:crypto";
import { mkdtemp, realpath, rm } from "node:fs/promises";
import { DatabaseSync } from "node:sqlite";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const home = await realpath(await mkdtemp(join(tmpdir(), "omni-ccr-")));
const data = join(home, "native");
const env = {
  PATH: process.env.PATH,
  HOME: home,
  API_PORT: "0",
  JWT_SECRET: randomBytes(32).toString("hex"),
  INITIAL_PASSWORD: randomBytes(24).toString("hex"),
  STORAGE_ENCRYPTION_KEY: randomBytes(32).toString("hex"),
  ARENA_ELO_SYNC_ENABLED: "false",
  OPENROUTER_PROVIDER_STATS_ENABLED: "false",
  DISABLE_SQLITE_AUTO_BACKUP: "true",
};
const path = join(data, "storage.sqlite");
async function run(enabled, test) {
  const server = spawn(resolve("target/debug/omniroute"), ["--server"], {
    cwd: home,
    env: { ...env, DATA_DIR: data, COMPRESSION_CCR_DURABLE_STORE: String(enabled) },
    stdio: ["ignore", "pipe", "inherit"],
  });
  const exit = once(server, "exit");

  try {
    const first = await Promise.race([
      once(server.stdout, "data"),
      exit.then(() => {
        throw Error("Server exited");
      }),
    ]);
    const base = new URL(first[0].toString().trim().split(" ")[1]).origin;
    const login = await fetch(base + "/api/auth/login", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ password: env.INITIAL_PASSWORD }),
    });
    assert.equal(login.status, 200);
    const cookie = login.headers.get("set-cookie").split(";")[0];

    await test(async (hash) => {
      const response = await fetch(base + "/api/compression/retrieve", {
        method: "POST",
        headers: { cookie, "content-type": "application/json" },
        body: JSON.stringify({ hash }),
      });
      assert.equal(response.status, 200);
      return response.json();
    });
  } finally {
    server.kill("SIGTERM");
    await exit;
  }
}
try {
  await run(true, async (get) => assert.deepEqual(await get("restart"), { found: false }));
  // Simulate an older installation in this test’s fresh database only.
  const db = new DatabaseSync(path);
  db.exec("DROP TABLE ccr_blocks;DELETE FROM _omniroute_migrations WHERE version='native026';");
  db.close();
  await run(false, async (get) => {
    const db = new DatabaseSync(path);
    assert.equal(
      db.prepare("SELECT name FROM _omniroute_migrations WHERE version='native026'").get().name,
      "ccr_blocks"
    );
    db.prepare(
      "INSERT INTO ccr_blocks(principal_id,hash,content,bytes,chars,lines,created_at,last_accessed_at,expires_at) VALUES ('__anon__','restart','value',5,5,1,1,1,?)"
    ).run(Date.now() + 60000);
    db.close();
    assert.deepEqual(await get("restart"), { found: false });
  });
  await run(true, async (get) =>
    assert.deepEqual(await get("restart"), { found: true, block: "value" })
  );
  console.log("CCR schema upgrade from native025, durable disable, restart and rehydration passed");
} finally {
  await rm(home, { recursive: true, force: true });
}
