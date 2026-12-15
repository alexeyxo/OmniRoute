import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const random = () => randomBytes(32).toString("hex");
let child, home, done;
export async function start() {
  home = await mkdtemp(join(tmpdir(), "omniroute-rotation-"));
  const probe = createServer();
  probe.listen(0, "127.0.0.1");
  await once(probe, "listening");
  const port = String(probe.address().port);
  await new Promise((resolve) => probe.close(resolve));
  const password = random();
  const base = "http://127.0.0.1:" + port;
  child = spawn(resolve(process.env.RUST_BINARY || "target/release/omniroute"), ["--server"], {
    cwd: home,
    stdio: ["ignore", "ignore", "inherit"],
    env: {
      PATH: process.env.PATH, HOME: home, DATA_DIR: join(home, "data"),
      API_HOST: "127.0.0.1", API_PORT: port, INITIAL_PASSWORD: password,
      JWT_SECRET: random(), STORAGE_ENCRYPTION_KEY: random(), REQUIRE_API_KEY: "true",
      ARENA_ELO_SYNC_ENABLED: "false", OPENROUTER_PROVIDER_STATS_ENABLED: "false",
    },
  });
  done = once(child, "close");
  for (let i = 0; i < 200; i++) {
    if (child.exitCode !== null || !child.pid) throw Error("Server failed to start");
    if (await fetch(base + "/api/health").then(r => r.ok, () => false)) break;
    await delay(50);
  }
  let cookie = "";
  const request = async (path, method, data, headers = {}) => {
    const r = await fetch(base + path, {
      method, headers: { cookie, "content-type": "application/json", ...headers },
      body: JSON.stringify(data), signal: AbortSignal.timeout(15000),
    });
    if (path === "/api/auth/login") cookie = r.headers.get("set-cookie")?.split(";")[0];
    return { status: r.status, value: await r.json().catch(() => null) };
  };
  assert.equal((await request("/api/auth/login", "POST", { password })).status, 200);
  assert(cookie);
  return Object.assign(request, { home });
}

export async function shutdown() {
  if (child?.pid) {
    child.kill("SIGTERM");
    const timeout = setTimeout(() => child.kill("SIGKILL"), 5000);
    try { await done; } finally { clearTimeout(timeout); }
  }
  if (home) await rm(home, { force: true, recursive: true });
}
