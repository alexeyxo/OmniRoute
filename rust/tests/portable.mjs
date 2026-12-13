import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const cwd = await mkdtemp(join(tmpdir(), "omniroute-portable-"));
try {
  execFileSync("tar", ["-xzf", resolve(process.argv[2]), "-C", cwd]);
  const data = join(cwd, "db");
  const child = spawn(join(cwd, "omniroute"), ["--server"], {
    cwd,
    stdio: ["ignore", "pipe", "inherit"],
    env: {
      PATH: "",
      DATA_DIR: data,
      ARENA_ELO_SYNC_ENABLED: "false",
      OPENROUTER_PROVIDER_STATS_ENABLED: "false",
      API_PORT: "0",
    },
  });
  const exit = once(child, "exit");
  try {
    const output = await Promise.race([
      once(child.stdout, "data").then(([chunk]) => chunk.toString().trim()),
      exit.then(() => {
        throw Error("Rust server exited during startup");
      }),
      delay(10000, null, { ref: false }).then(() => {
        throw Error("Startup timed out");
      }),
    ]);
    const url = new URL(output.split(" ")[1]);
    const res = await fetch(url);
    assert.equal(res.status, 200);
    const html = await res.text();
    const js = html.match(/src="([^"]+\.js)"/)[1];
    const script = await fetch(new URL(js, url));
    assert.equal(script.status, 200);
    assert.match(script.headers.get("content-type"), /javascript/);
    await script.arrayBuffer();
    for (const name of ["loader.js", "editor/editor.main.js"]) {
      const asset = await fetch(new URL("/monaco/vs/" + name, url));
      assert.equal(asset.status, 200);
      assert.match(asset.headers.get("content-type"), /javascript/);
      await asset.arrayBuffer();
    }
    const settings = await fetch(new URL("/api/settings", url));
    assert.equal(settings.status, 200);
    assert.equal(settings.headers.get("x-omniroute-backend"), "rust");
    assert.equal((await settings.json()).dashboardPort, Number(url.port));
    for (const key of ["storage.key", "session.key"])
      assert.equal((await stat(join(data, key))).mode & 0o077, 0);
    console.log("Archive passed with empty PATH, isolated SQLite and bundled dashboard");
  } finally {
    child.kill("SIGTERM");
    await exit;
  }
} finally {
  await rm(cwd, { recursive: true, force: true });
}
