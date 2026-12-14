// No real daemons or listeners. The native child only sees fixture binaries.
// Reference subprocesses are confined to the same stub, including PATH lookup.
import assert from "node:assert/strict";
import cp from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import { promisify } from "node:util";
import { join } from "node:path";
import { mkdir, writeFile } from "node:fs/promises";
import { start, shutdown } from "./rust-server-fixture.mjs";
import { paired } from "./rust-evidence.mjs";
import { makeManagementSessionRequest } from "../helpers/managementSession.ts";

const { execFile, spawn } = cp;
const forbidden = [];
let cleanup, bin;
async function setup(env, home) {
  bin = join(home, "bin");
  env.PATH = bin;
  await writeFile(
    join(bin, "tailscale"),
    `#!/bin/sh
if [ "$1" = "--socket" ]; then shift 2; fi
case "$*" in
"status --json") echo '{"BackendState":"Running","Self":{"DNSName":"stage.example.test."}}' ;;
"funnel status --json") if [ -f "$HOME/.running" ]; then echo '{"AllowFunnel":{"stage.example.test:443":true}}'; else echo '{}'; fi ;;
"funnel --bg reset"|"funnel "*" off") /bin/rm -f "$HOME/.running" ;;
"funnel --bg "*) : > "$HOME/.running"; echo 'https://stage.example.test' ;;
*) exit 2 ;;
esac
`,
    { mode: 0o700 }
  );
  await writeFile(
    join(bin, "ngrok"),
    `#!/bin/sh
echo '{"url":"https://fixture.invalid"}'
exec /bin/sleep 15
`,
    { mode: 0o700 }
  );
}
try {
  const rust = await start(true, [], { setup });
  const home = join(rust.home, "ts");
  await mkdir(home);
  Object.assign(process.env, {
    HOME: home,
    DATA_DIR: join(home, "data"),
    API_PORT: new URL(rust.base).port,
    DISABLE_SQLITE_AUTO_BACKUP: "1",
    ARENA_ELO_SYNC_ENABLED: "false",
    OPENROUTER_PROVIDER_STATS_ENABLED: "false",
  });
  for (const name of ["TAILSCALE_BIN", "TAILSCALED_BIN", "TAILSCALE_AUTHKEY", "NGROK_AUTHTOKEN"])
    delete process.env[name];
  cleanup = (await import("../../src/lib/db/core.ts")).resetDbInstance;
  const cli = join(bin, "tailscale");
  const reject = (name) => {
    forbidden.push(name);
    throw Error("Unexpected command: " + name);
  };
  cp.execFile = reject;
  cp.execFile[promisify.custom] = async (file, args, options) => {
    if (file === "which" && args[0] === "tailscale") return { stdout: cli + "\n", stderr: "" };
    if (file === "which" && args[0] === "brew") throw Error("Not installed");
    if (file !== cli) return reject(file);
    return promisify(execFile)(file, args, options);
  };
  cp.spawn = (file, ...args) => (file === cli ? spawn(file, ...args) : reject(file));
  syncBuiltinESMExports();
  async function compare(action, body = {}) {
    const path = "/api/tunnels/" + action;
    const ref = await import("../../src/app" + path + "/route.ts");
    const res = await ref.POST(
      await makeManagementSessionRequest(rust.base + path, { method: "POST", body })
    );
    const native = await rust(path, "POST", body);
    assert.equal(res.status, 200, action);
    assert.equal(native.status, 200, JSON.stringify(native.value));
    assert.equal(native.mime, res.headers.get("content-type").split(";")[0]);
    const events = (text) =>
      text
        .trim()
        .split(/\r?\n\r?\n/)
        .map((chunk) => {
          const [event, data] = chunk.split(/\r?\n/);
          return [event, JSON.parse(data.slice(5))];
        });
    if (action.endsWith("/install")) {
      const expected = events(await res.text());
      assert.equal(expected.at(-1)[0], "event: done");
      assert.deepEqual(events(native.value), expected);
    } else {
      assert.deepEqual(native.value, await res.json());
    }
    paired("POST", path, 200);
    console.log("PASS", action, body.action || "");
    return native.value;
  }
  for (const a of ["start-daemon", "login", "install", "enable", "disable"]) {
    const reply = await compare("tailscale/" + a);
    if (a === "enable" || a === "disable") assert.equal(reply.status.running, a === "enable");
  }
  await compare("ngrok", { action: "enable" });
  // Already-open listener on the reference side. No remote account is used.
  let closed = false;
  globalThis.__ngrokListener = {
    url: () => "https://fixture.invalid",
    close: async () => {
      closed = true;
    },
  };
  assert.equal(
    (await compare("ngrok", { action: "enable", authToken: "fixture" })).status.running,
    true
  );
  assert.equal((await compare("ngrok", { action: "disable" })).status.running, false);
  assert.ok(closed);
  const { stopTailscaleDaemon } = await import("../../src/lib/tailscaleTunnel.ts");
  const pidDir = join(process.env.DATA_DIR, "tailscale");
  await mkdir(pidDir, { recursive: true });
  const kill = process.kill;
  const signals = [];
  try {
    process.kill = (...args) => {
      signals.push(args);
      return false;
    };
    for (const value of ["1", "-2", "42garbage", "4294967297", String(process.pid)]) {
      await writeFile(join(pidDir, ".tailscaled.pid"), value);
      await stopTailscaleDaemon();
    }
    assert.deepEqual(signals, []);
  } finally {
    process.kill = kill;
  }
  assert.deepEqual(forbidden, []);
} finally {
  delete globalThis.__ngrokListener;
  Object.assign(cp, { execFile, spawn });
  syncBuiltinESMExports();
  cleanup?.();
  await shutdown();
}
