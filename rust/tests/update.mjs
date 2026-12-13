// Run against an older local native binary that already supports the update API.
// Both the installation and its database live in a fresh temporary directory.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, mkdir, cp, readFile, readdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { resolve, join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
const [old, archive, version] = process.argv.slice(2);
assert(old && archive && version, "Expected older executable, update archive, release version");
const dir = await mkdtemp(join(tmpdir(), "omni-upgrade-"));
const exe = join(dir, "omniroute");
const password = randomBytes(18).toString("hex");
const endpoint = "/api/system/version";
const digest = createHash("sha256")
  .update(await readFile(archive))
  .digest("hex");
async function run(sha, expected) {
  const child = spawn(exe, ["--server"], {
    cwd: dir,
    stdio: ["ignore", "pipe", "inherit"],
    env: {
      HOME: dir,
      PATH: "",
      DATA_DIR: join(dir, "data"),
      INITIAL_PASSWORD: password,
      ARENA_ELO_SYNC_ENABLED: "false",
      OPENROUTER_PROVIDER_STATS_ENABLED: "false",
      API_PORT: "0",
      OMNIROUTE_UPDATE_PACKAGE: resolve(archive),
      OMNIROUTE_UPDATE_SHA256: sha,
      OMNIROUTE_UPDATE_VERSION: version,
    },
  });
  const done = once(child, "exit");
  try {
    const ready = () =>
      Promise.race([
        once(child.stdout, "data").then(([b]) => new URL(b.toString().split(" ")[1]).origin),
        done.then(() => {
          throw Error("Early exit");
        }),
        delay(30000, null, { ref: false }).then(() => {
          throw Error("Server startup timeout");
        }),
      ]);
    const root = await ready();
    const api = (url, options) =>
      fetch(root + url, { ...options, signal: AbortSignal.timeout(30000) });
    const login = await api("/api/auth/login", {
      method: "POST",
      body: JSON.stringify({ password }),
      headers: { "content-type": "application/json" },
    });
    assert.equal(login.status, 200);
    const headers = { cookie: login.headers.get("set-cookie").split(";")[0] };
    const read = async (url) => (await api(url, { headers })).json();
    const info = await read(endpoint);
    assert.equal(info.updateAvailable, true);
    const machine = (await read("/api/settings")).machineId;
    assert.equal((await api(endpoint, { method: "POST" })).status, 401);
    const result = await api(endpoint, {
      method: "POST",
      headers: { ...headers, accept: "application/json" },
    });
    const data = await result.json();
    if (!expected) {
      assert.equal(result.status, 400);
      assert.match(data.error, /checksum/);
      assert.equal((await read(endpoint)).current, info.current);
    } else {
      assert.equal(result.status, 200, JSON.stringify(data));
      assert.equal(data.to, version);
      assert.equal(await ready(), root);
      const updated = await read(endpoint);
      assert.equal(updated.current, version);
      assert.equal(updated.updateAvailable, false);
      assert.equal((await read("/api/settings")).machineId, machine);
      assert.equal((await api("/dashboard")).status, 200);
      const previous = (await readdir(dir)).find((s) => s.startsWith(".omniroute-previous-"));
      assert.ok(previous);
      assert.equal(
        await readFile(join(dir, previous, "dashboard/index.html"), "utf8"),
        "old panel"
      );
      const noop = await (await api(endpoint, { method: "POST", headers })).json();
      assert.equal(noop.success, false);
      console.log("Native update passed", info.current, "->", version);
    }
  } finally {
    child.kill("SIGTERM");
    await done;
  }
}
try {
  await cp(old, exe);
  await mkdir(join(dir, "dashboard"));
  await writeFile(join(dir, "dashboard/index.html"), "old panel");
  await run("0".repeat(64), false);
  await run(digest, true);
} finally {
  await rm(dir, { recursive: true, force: true });
}
