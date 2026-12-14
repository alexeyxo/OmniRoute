import { createServer } from "node:net";
import { once } from "node:events";
import { paired } from "./rust-evidence.mjs";
import assert from "node:assert/strict";
import { join, dirname } from "node:path";
import { mkdir, writeFile, appendFile } from "node:fs/promises";
import { setTimeout as delay } from "node:timers/promises";
const programs = {
  "9router": "9router/node_modules/9router/app/server.js",
  bifrost: "bifrost/node_modules/@maximhq/bifrost/bin.js",
  cliproxy: "../bin/cliproxyapi",
  dario: "dario/node_modules/@askalf/dario/dist/cli.js",
  llmlingua: "llmlingua/server.mjs",
  mux: "mux/node_modules/mux/dist/cli/index.js",
  openwa: "openwa/node_modules/@open-wa/wa-automate/bin/server.js",
  singbox: "singbox/sing-box",
};
// Use the original route handlers and supervisor. Only the child program and
// probe interval are replaced. Run sequentially so both can use the same port.
async function referenceCycle(name, file, port, install) {
  const { registerSupervisor, unregisterSupervisor } =
    await import("../../src/lib/services/registry.ts");
  const { ServiceSupervisor } = await import("../../src/lib/services/ServiceSupervisor.ts");
  const { getDbInstance } = await import("../../src/lib/db/core.ts");
  getDbInstance().prepare(install).run(name);
  const supervisor = new ServiceSupervisor({
    tool: name,
    port: Number(port),
    healthUrl: () => "http://127.0.0.1:" + port + "/health",
    healthIntervalMs: 500,
    stopTimeoutMs: 2000,
    logsBufferBytes: 5242880,
    spawnArgs: () => ({ command: process.execPath, args: [file], cwd: dirname(file), env: {} }),
  });
  registerSupervisor(supervisor);
  const expected = {};
  try {
    for (const method of ["start", "restart", "stop"]) {
      const mod = await import("../../src/app/api/services/" + name + "/" + method + "/route.ts");
      const response = await mod.POST();
      const result = await response.json();
      assert.equal(response.status, 200, name + " " + method + " " + JSON.stringify(result));
      expected[method] = normalize(result);
      if (name === "mux" && method === "restart") {
        const logs = await import("../../src/app/api/services/[name]/logs/route.ts");
        for (
          let n = 0;
          n < 50 &&
          !supervisor
            .getRingBuffer()
            .snapshot()
            .some((row) => row.line.includes("fixture ready " + result.pid));
          n++
        )
          await delay(100);
        const ac = new AbortController();
        try {
          const res = await logs.GET(
            new Request("http://localhost/api/services/mux/logs?tail=1&filter=READY", {
              signal: ac.signal,
            }),
            { params: Promise.resolve({ name }) }
          );
          assert.equal(res.status, 200);
          assert.match(res.headers.get("content-type"), /event-stream/);
          const reader = res.body.getReader();
          const first = new TextDecoder().decode((await reader.read()).value);
          const next = new TextDecoder().decode((await reader.read()).value);
          assert.match(first, /event: snapshot/);
          assert.match(first, /fixture ready/);
          assert.match(next, /event: log/);
          await reader.cancel();
        } finally {
          ac.abort();
        }
      }
    }
  } finally {
    await supervisor.stop();
    unregisterSupervisor(name);
  }
  return expected;
}
function normalize(result) {
  if (result.state === "running") {
    assert.ok(Number.isInteger(result.pid) && result.pid > 0);
    assert.ok(Number.isFinite(Date.parse(result.startedAt)));
    assert.equal(result.health, "healthy");
    return { ...result, pid: "child", startedAt: "timestamp" };
  }
  return result;
}
export default async function services({ call, pair, restart, home, data, session }) {
  const savedFetch = globalThis.fetch;
  const savedPath = process.env.PATH;
  const fake = join(home, "offline");
  await mkdir(fake);
  try {
    process.env.PATH = fake;
    globalThis.fetch = async () => {
      throw new Error("offline fixture");
    };
    for (const name of Object.keys(programs)) {
      const prefix = "services/" + name + "/";
      for (const op of ["start", "restart"]) await pair(prefix + op, "POST", 409);
      await pair(prefix + "status", "GET", 200);
      await pair(prefix + "stop", "POST", 200);
    }
    await pair("services/[name]/logs", "GET", 404, undefined, { name: "unknown" });
    await pair("services/9router/rotate-key", "POST", 200);
  } finally {
    globalThis.fetch = savedFetch;
    process.env.PATH = savedPath;
  }
  const available = createServer().listen(0, "127.0.0.1");
  await once(available, "listening");
  const port = String(available.address().port);
  await new Promise((resolve) => available.close(resolve));
  // All fixture processes run sequentially.
  const db = await restart(
    Object.fromEntries(
      [
        "NINEROUTER_PORT",
        "BIFROST_PORT",
        "CLIPROXYAPI_PORT",
        "DARIO_PORT",
        "LLMLINGUA_PORT",
        "MUX_SERVICE_PORT",
        "OPENWA_SERVICE_PORT",
        "SINGBOX_PORT",
      ].map((k) => [k, port])
    )
  );
  const denied = await call("services/mux/start", "POST", undefined, {
    cookie: session(),
    "x-forwarded-for": "127.0.0.1",
  });
  assert.equal(denied.status, 403);
  const read = async (p, method = "GET", headers) => {
    const r = await call("services/" + p, method, undefined, headers);
    const body = await r.json();
    assert.equal(r.status, 200, p + " " + r.status + " " + (body.error?.message ?? ""));
    return body;
  };
  for (const [name, rel] of Object.entries(programs)) {
    const prefix = name + "/";
    const file = join(data, "services", rel);
    await mkdir(dirname(file), { recursive: true });
    await writeFile(
      file,
      "#!/usr/bin/env node\n" +
        `
 import("node:http").then(({createServer})=>{
 createServer((req,res)=>res.end("ok")).listen(${port},"127.0.0.1");
 });
 console.log("fixture ready",process.pid,process.env.MUX_SERVER_AUTH_TOKEN||"");
 setInterval(()=>console.log("fixture ready",process.pid,process.env.MUX_SERVER_AUTH_TOKEN||""),100);
 `,
      { mode: 0o700 }
    );
    const install =
      "INSERT INTO version_manager(tool,status,installed_version) VALUES(?,'installed','1.2.3') ON CONFLICT(tool) DO UPDATE SET status='installed',installed_version='1.2.3'";
    db.prepare(install).run(name);
    const expected = await referenceCycle(name, file, port, install);
    const post = (op) => read(prefix + op, "POST");
    try {
      const [a, b] = await Promise.all([post("start"), post("start")]);
      assert.deepEqual(normalize(a), expected.start, name + " start");
      assert.equal(a.state, "running");
      assert.equal(a.pid, b.pid);
      assert.ok(a.pid > 0);
      const current = await read(prefix + "status");
      assert.equal(current.pid, a.pid);
      assert.equal(current.installedVersion, "1.2.3");
      const restarted = await post("restart");
      assert.deepEqual(normalize(restarted), expected.restart, name + " restart");
      assert.equal(restarted.state, "running");
      assert.notEqual(restarted.pid, a.pid);
      if (name === "9router") {
        const result = await post("rotate-key");
        assert.deepEqual(result, { restarted: true, keyRotated: true });
      }
      if (name === "mux") {
        // Wait for the new process, not a log line from its predecessor.
        const ready = async () => {
          const snapshot = await call("services/mux/logs?tail=1");
          const reader = snapshot.body.getReader();
          const first = new TextDecoder().decode((await reader.read()).value);
          await reader.cancel();
          return first.includes("fixture ready " + restarted.pid);
        };
        for (let attempt = 0; attempt < 50 && !(await ready()); attempt++) await delay(100);
        assert.ok(await ready());
        const stream = await call("services/mux/logs?tail=1&filter=READY");
        assert.equal(stream.status, 200);
        assert.match(stream.headers.get("content-type"), /event-stream/);
        const reader = stream.body.getReader();
        const first = new TextDecoder().decode((await reader.read()).value);
        const next = new TextDecoder().decode((await reader.read()).value);
        await reader.cancel();
        assert.match(next, /event: log/);
        assert.doesNotMatch(next, /mx_/);
        assert.match(first, /event: snapshot/);
        assert.match(first, /fixture ready/);
        assert.doesNotMatch(first, /mx_/);
        paired("GET", "/api/services/[name]/logs", stream.status);
      }
    } finally {
      const stopped = await post("stop");
      assert.deepEqual(stopped, expected.stop, name + " stop");
      assert.equal(stopped.state, "stopped");
      assert.equal((await read(prefix + "status")).pid, null);
      for (const action of ["start", "restart", "stop"])
        paired("POST", "/api/services/" + prefix + action, 200);
    }
  }
  const crashing = join(data, "services", programs.dario);
  await appendFile(crashing, "setTimeout(()=>process.exit(17),1500);\n");
  await read("dario/start", "POST");
  const state = db.prepare("SELECT status,pid FROM version_manager WHERE tool='dario'");
  for (let i = 0; i < 50 && state.get().status !== "error"; i++) await delay(100);
  assert.equal(state.get().status, "error");
  assert.equal(state.get().pid, null);
  assert.equal((await read("dario/status")).state, "error");
  await read("dario/stop", "POST");
  console.log(
    "24 paired lifecycle responses on 8 managed services, concurrent start, restart, rotation, log snapshot and stop passed"
  );
}
