// Exercise the real TypeScript handlers against an isolated reference database.
import { nativeRequest } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { randomBytes } from "node:crypto";
import { mkdtemp, rm, mkdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import "tsx/esm";
import { statsFixture } from "./openrouter-stats.mjs";
const home = await mkdtemp(join(tmpdir(), "omni-key-policies-"));
const data = join(home, "native");
const reference = join(home, "reference");
const password = randomBytes(24).toString("hex");
const stats = await statsFixture();
const { arenaFixture } = await import("./intelligence.mjs");
const arena = await arenaFixture();
const env = {
  ...arena.env,
  OMNIROUTE_OPENROUTER_STATS_URL: stats.origin,
  PATH: process.env.PATH,
  HOME: home,
  OMNIROUTE_CHAT_VIRTUAL_LANES: "0",
  OMNIROUTE_DECISION_API_KEY: "",
  EXPOSE_CC_DISCOVERY_ALIASES: "true",
  API_KEY_SECRET: randomBytes(32).toString("hex"),
  JWT_SECRET: randomBytes(32).toString("hex"),
  STORAGE_ENCRYPTION_KEY: randomBytes(32).toString("hex"),
  INITIAL_PASSWORD: password,
  ARENA_ELO_SYNC_ENABLED: "false",
  OPENROUTER_PROVIDER_STATS_ENABLED: "false",
  API_PORT: "0",
  OMNIROUTE_LOG_EXPORT_CRON: "0 0 1 " + (((new Date().getUTCMonth() + 1) % 12) + 1) + " *",
  OMNIROUTE_BATCH_POLL_MS: "60000",
};
await mkdir(reference);
Object.assign(process.env, env, { DATA_DIR: reference });
const server = spawn("target/debug/omniroute", ["--server"], {
  env: { ...env, DATA_DIR: data },
  stdio: ["ignore", "pipe", "inherit"],
});
const exit = once(server, "exit");
try {
  const first = await Promise.race([
    once(server.stdout, "data"),
    exit.then(() => {
      throw Error("Startup failed");
    }),
  ]);
  const base = new URL(first[0].toString().split(" ")[1]).origin;
  const api = (path, options = {}) => nativeRequest(base + "/api/" + path, options);
  const login = await api("auth/login", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ password }),
  });
  assert.equal(login.status, 200);
  const cookie = login.headers.get("set-cookie").split(";")[0];
  const { getDbInstance, closeDbInstance } = await import("../../src/lib/db/core.ts");
  const refDb = getDbInstance();
  const dbs = [new DatabaseSync(join(data, "storage.sqlite")), refDb];
  // The running native server can still hold a WAL write lock during fixture cleanup.
  dbs[0].exec("PRAGMA busy_timeout = 5000");
  const { checkKeyGroups } = await import("./key-groups.mjs");
  try {
    // Replace-mode import intentionally removes every visible combo. Run its
    // suite in a separate process with a fresh pair of disposable databases.
    if (process.argv.includes("--combos")) {
      const { checkCombos } = await import("./combos.mjs");
      await checkCombos({ api, base, cookie, dbs });
    } else {
      const { checkUsageReceipts } = await import("./usage-receipts.mjs");
      await checkUsageReceipts({ api, cookie, base, dbs });
      const { checkKeyQuota } = await import("./key-quota.mjs");
      await checkKeyQuota({ api, base, cookie, dbs });
      const { checkTokenLimits } = await import("./token-limits.mjs");
      await checkTokenLimits({ api, base, cookie, dbs });
      const { checkProviderHealth } = await import("./provider-health.mjs");
      await checkProviderHealth({ api, cookie, base, dbs });
      const { checkRankings } = await import("./rankings.mjs");
      await checkRankings({ api, cookie, base, dbs });
      await arena.compare({ api, cookie, base, dbs });
      await arena.timer(env, home);
      await stats.compare({ base, api, cookie, data, reference });
      await stats.checkTimer(env, join(home, "timer"));
      const { checkOpenRouter } = await import("./openrouter.mjs");
      await checkOpenRouter({ base, api, cookie, dbs });
      await checkKeyGroups({ base, api, cookie, dbs });
      const { checkRotation } = await import("./key-rotation.mjs");
      await checkRotation({ base, api, cookie, dbs });
      const { checkQdrant } = await import("./qdrant.mjs");
      await checkQdrant({ api, base, cookie, dbs });
      const { checkTemplates } = await import("./key-templates.mjs");
      await checkTemplates({ api, base, cookie, dbs });
      const { checkCacheConfig } = await import("./cache-config.mjs");
      await checkCacheConfig({ api, base, cookie, dbs });
    }
  } finally {
    dbs[0].close();
    const { flushPayloadTraffic } = await import("../../src/lib/db/proxyTraffic.ts");
    flushPayloadTraffic();
    closeDbInstance();
  }
} finally {
  arena.close();
  stats.close();
  server.kill("SIGTERM");
  await exit;
  await rm(home, { recursive: true, force: true });
}
