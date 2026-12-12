// Exercise the actual native updater in a disposable portable installation.
// No checkout, package installation, or process-manager command runs on the host.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFile, writeFile, mkdir, copyFile, readdir } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
const next = "4.0.0";
const versions = [];
export async function prepareUpgrade({ ts, tmp, env, dir, binary }) {
  const version = JSON.parse(
    await readFile(ts ? join(dir, "package.json") : "package.json", "utf8")
  ).version;
  versions.push(version);
  if (ts) {
    env.AUTO_UPDATE_MODE = "source";
    await mkdir(join(tmp, ".git"));
    for (const name of ["git", "npm", "node", "pm2"]) {
      await writeFile(
        join(tmp, "bin", name),
        `#!/bin/sh
echo "${name} $*" >> "$HOME/commands"
case "${name} $1" in
 "npm info") echo '"${next}"' ;;
 "git rev-parse") echo fixture ;;
esac
`,
        { mode: 0o700 }
      );
    }
    env.PATH = join(tmp, "bin");
    return;
  }
  const executable = join(tmp, "omniroute");
  await copyFile(binary, executable);
  await mkdir(join(tmp, "dashboard"));
  await writeFile(join(tmp, "dashboard/index.html"), "previous");
  const root = join(tmp, "candidate");
  await mkdir(join(root, "dashboard"), { recursive: true });
  await writeFile(join(root, "dashboard/index.html"), "next");
  await writeFile(
    join(root, "omniroute"),
    `#!/bin/sh
case "$1" in
 --version) echo "omniroute ${next}" ;;
 --server) echo "$API_PORT" > "$HOME/activated" ;;
 *) exit 1 ;;
esac
`,
    { mode: 0o700 }
  );
  const file = join(tmp, "candidate.tar.gz");
  execFileSync("tar", ["-czf", file, "omniroute", "dashboard"], {
    cwd: root,
    env: { ...env, COPYFILE_DISABLE: "1" },
  });
  env.OMNIROUTE_UPDATE_VERSION = next;
  env.OMNIROUTE_UPDATE_PACKAGE = file;
  env.OMNIROUTE_UPDATE_SHA256 = createHash("sha256")
    .update(await readFile(file))
    .digest("hex");
  return { executable };
}
export async function upgrade({ native, base, cookie, done, home }) {
  const response = await fetch(base + "/api/system/version", {
    method: "POST",
    headers: { cookie },
    signal: AbortSignal.timeout(20000),
  });
  const mime = response.headers.get("content-type").split(";")[0];
  assert.equal(response.status, 200);
  const current = versions[Number(native)];
  assert.equal(mime, "text/event-stream");
  const events = (await response.text())
    .split("\n")
    .filter((l) => l.startsWith("data: "))
    .map((l) => JSON.parse(l.slice(6)));
  const last = events.at(-1);
  assert.equal(last.step, "complete");
  assert.equal(last.status, "done");
  assert.equal(last.from, current);
  assert.equal(last.to, next);
  const cacheControl = response.headers.get("cache-control");
  assert.equal(
    cacheControl,
    !native && process.argv.includes("--original") ? "no-cache" : "no-cache, no-store, no-transform"
  );
  assert.equal(last.message, "Update to v" + next + " complete!");
  assert(events.some((v) => v.step === "install" && v.status === "done"));
  assert(events.some((v) => v.step === "restart" && v.status === "running"));
  assert(!events.some((v) => v.status === "failed"));
  if (native) {
    const [exit] = await Promise.race([done, delay(10000, [null], { ref: false })]);
    assert.equal(exit, 0);
    assert.equal((await readFile(join(home, "activated"), "utf8")).trim(), new URL(base).port);
    assert.equal(await readFile(join(home, "dashboard/index.html"), "utf8"), "next");
    const backup = (await readdir(home)).find((f) => f.startsWith(".omniroute-previous-"));
    assert.equal(await readFile(join(home, backup, "dashboard/index.html"), "utf8"), "previous");
  } else {
    const commands = await readFile(join(home, "commands"), "utf8");
    for (const cmd of ["git checkout v" + next, "npm run build", "pm2 restart omniroute"])
      assert(commands.includes(cmd), cmd);
  }
  return { mime, cacheControl, current, target: next, status: response.status, terminal: last };
}
