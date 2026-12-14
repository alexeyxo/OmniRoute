// These endpoints intentionally terminate the disposable standalone server.
// The native process reopens the listener itself when restarting.
import assert from "node:assert/strict";
import { start, shutdown } from "./rust-server-fixture.mjs";
import { paired } from "./rust-evidence.mjs";
import { once } from "node:events";
import { createServer } from "node:net";
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
async function setup(env, dir) {
  const socket = createServer().listen(0, "127.0.0.1");
  await once(socket, "listening");
  const port = socket.address().port;
  await new Promise((done) => socket.close(done));
  env.HEADROOM_TEST_ORIGIN = "http://127.0.0.1:" + port;
  env.HEADROOM_URL = env.HEADROOM_TEST_ORIGIN;
  const binary = join(dir, "bin/headroom");
  await writeFile(
    binary,
    `#!${process.execPath}
const port=Number(process.argv[process.argv.indexOf("--port")+1]);
if(port!==${port})process.exit(1);
require("node:http").createServer((req,res)=>{
  res.setHeader("content-type","application/json");
  res.end(JSON.stringify({healthy:true,version:"fixture"}));
}).listen(port,"127.0.0.1");
setTimeout(()=>process.exit(0),45000);
`,
    { mode: 0o700 }
  );
  await writeFile(
    join(dir, "bin/which"),
    '#!/bin/sh\nif [ "$1" = headroom ]; then echo "' +
      binary +
      '"; else exec /usr/bin/which "$@"; fi\n',
    { mode: 0o700 }
  );
  setup.ports.push(port);
}
setup.ports = [];
async function exit(s) {
  const ac = new AbortController();
  try {
    const [code, signal] = await Promise.race([s.done, delay(15000, [], { signal: ac.signal })]);
    assert.ok(
      code === 0 || signal === "SIGTERM",
      "server did not stop cleanly " + code + " " + signal
    );
  } finally {
    ac.abort();
  }
}
async function pair(path, servers) {
  const replies = await Promise.all(servers.map((s) => s(path, "POST", {})));
  assert.deepEqual(
    replies.map((r) => r.status),
    [200, 200],
    path
  );
  assert.equal(replies[0].mime, replies[1].mime);
  return replies.map((r) => r.value);
}
try {
  const ts = await start(false, [], { media: true, setup });
  const rs = await start(true, [], { setup });
  const servers = [ts, rs];
  for (const [i, s] of servers.entries()) {
    const r = await s("/api/settings", "PATCH", {
      headroomUrl: "http://127.0.0.1:" + setup.ports[i],
    });
    assert.equal(r.status, 200);
  }
  const started = await pair("/api/headroom/start", servers);
  const stopped = await pair("/api/headroom/stop", servers);
  for (const [i, v] of stopped.entries()) {
    assert.ok(Number.isInteger(v.pid) && v.pid > 1);
    assert.equal(v.pid, started[i].pid);
    assert.deepEqual(v, { pid: v.pid, stopped: true });
  }
  paired("POST", "/api/headroom/stop", 200);
  const restart = await pair("/api/restart", servers);
  assert.deepEqual(restart, [{ status: "restarting" }, { status: "restarting" }]);
  await exit(ts);
  assert.equal((await rs("/api/auth/status", "GET")).value.authenticated, true);
  paired("POST", "/api/restart", 200);
  const next = await start(false, [], { media: true });
  const result = await pair("/api/shutdown", [next, rs]);
  assert.deepEqual(result[0], { success: true, message: "Shutting down..." });
  assert.deepEqual(result[0], result[1]);
  await Promise.all([exit(next), exit(rs)]);
  paired("POST", "/api/shutdown", 200);
  console.log("Headroom stop, restart and shutdown passed on isolated processes");
} finally {
  await shutdown();
}
