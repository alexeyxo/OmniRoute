// Both installers see the same inert archive, without installing a host service.
import assert from "node:assert/strict";
import { buildTarGz } from "../helpers/tarGzFixture.ts";
import { createHash } from "node:crypto";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { prepareRelease } from "../../rust/tests/stage-one/positive.mjs";
import { start, shutdown } from "./rust-server-fixture.mjs";
import { paired } from "./rust-evidence.mjs";

const platform = process.platform + "-" + (process.arch === "arm64" ? "arm64" : "amd64");
const version = "1.14.1",
  folder = "sing-box-" + version + "-" + platform;
const asset =
  "github.com/SagerNet/sing-box/releases/download/v" + version + "/" + folder + ".tar.gz";
const inert = "package test data only\n";
let archive, checksum, reset;
let corrupt = false,
  fetches = 0;
function content() {
  fetches++;
  return corrupt ? Buffer.from("broken") : archive;
}
const release = {
  prepareRelease,
  async upstream(req, res) {
    if (req.url !== "/fixture/" + asset) return false;
    res.end(content());
    return true;
  },
};
function setup(env) {
  archive = buildTarGz([{ name: folder + "/sing-box", content: inert }]);
  checksum = createHash("sha256").update(archive).digest("hex");
  env.SINGBOX_TEST_SHA256 = checksum;
}

async function installer(rust, dirs) {
  const { SINGBOX_CHECKSUMS } = await import("../../src/lib/services/installers/singbox.ts");
  const routes = {
    install: await import("../../src/app/api/services/singbox/install/route.ts"),
    update: await import("../../src/app/api/services/singbox/update/route.ts"),
  };
  const previous = SINGBOX_CHECKSUMS[platform];
  const original = globalThis.fetch;
  const roots = dirs.map((dir) => join(dir, "services/singbox"));
  const config = JSON.stringify({ log: { level: "warn" }, inbounds: [], outbounds: [] });
  const manifest = (v) => ({ name: "omniroute-singbox-host", private: true, version: v });
  for (const root of roots) {
    await mkdir(root, { recursive: true });
    await writeFile(join(root, "config.json"), config);
  }
  async function compare(name, status = 200) {
    const path = "/api/services/singbox/" + name;
    const handlers = routes[name];
    assert.equal(globalThis.fetch, localFetch);
    const before = fetches;
    const a = await handlers.POST(new Request(rust.base + path, { method: "POST", body: "{}" }));
    const ts = await a.json();
    const b = await rust(path, "POST", {});
    assert.equal(a.status, status, JSON.stringify(ts));
    assert.equal(b.status, status, JSON.stringify(b.value));
    if (status !== 200) return;
    for (const [i, v] of [ts, b.value].entries()) {
      if (name === "install") {
        assert.equal(v.installPath, roots[i]);
        assert.ok(Number.isFinite(v.durationMs) && v.durationMs >= 0);
        v.installPath = "<root>";
        v.durationMs = 0;
      }
    }
    assert.deepEqual(b.value, ts);
    assert.equal(fetches - before, ts.updated === false ? 0 : 2);
    paired("POST", path, status);
    return ts;
  }
  async function inspect() {
    for (const [i, root] of roots.entries()) {
      assert.equal(await readFile(join(root, "sing-box"), "utf8"), inert);
      assert.equal(await readFile(join(root, "config.json"), "utf8"), config);
      assert.deepEqual(
        JSON.parse(await readFile(join(root, "package.json"), "utf8")),
        manifest(version)
      );
      const db = new DatabaseSync(join(dirs[i], "storage.sqlite"), { readOnly: true });
      try {
        const row = db.prepare("SELECT * FROM version_manager WHERE tool='singbox'").get();
        assert.equal(row.installed_version, version);
        assert.equal(row.binary_path, join(root, "sing-box"));
        assert.equal(row.status, "stopped");
      } finally {
        db.close();
      }
    }
  }
  const localFetch = async (input, init) => {
    const url = String(input.url ?? input);
    if (url === "https://" + asset) return new Response(content());
    if (new URL(url).origin === rust.base) return original(input, init);
    throw Error("Unexpected external request");
  };
  try {
    SINGBOX_CHECKSUMS[platform] = checksum;
    globalThis.fetch = localFetch;
    assert.equal((await compare("install")).installedVersion, version);
    await inspect();
    assert.equal((await compare("update")).updated, false);
    for (const root of roots)
      await writeFile(join(root, "package.json"), JSON.stringify(manifest("1.0.0")));
    assert.deepEqual(await compare("update"), {
      updated: true,
      oldVersion: "1.0.0",
      newVersion: version,
    });
    corrupt = true;
    await compare("install", 500);
    await inspect();
    console.log("Paired sing-box install, pinned update, no-op and checksum rejection passed");
  } finally {
    SINGBOX_CHECKSUMS[platform] = previous;
    globalThis.fetch = original;
  }
}

async function bundledPlugins(rust) {
  const ts = await start(false, [], { media: true });
  const path = "/api/plugins/marketplace/install";
  const servers = [ts, rust];
  for (const name of ["request-logger", "theme-manager"]) {
    const version = "1.0.0";
    for (const expected of [400, 201, 409]) {
      const body = { name, version: expected === 400 ? "0.0.0" : version };
      const results = await Promise.all(servers.map((s) => s(path, "POST", body)));
      for (const r of results) assert.equal(r.status, expected, JSON.stringify(r.value));
      assert.equal(results[0].mime, results[1].mime);
      assert.deepEqual(results[0].value, results[1].value);
      if (expected === 201) assert.deepEqual(results[0].value, { name, version });
      paired("POST", path, expected);
    }
    const entries = [];
    for (const server of servers) {
      const db = new DatabaseSync(join(server.home, "data/storage.sqlite"), { readOnly: true });
      try {
        const row = db
          .prepare(
            "SELECT name,version,main,source,status,enabled,plugin_dir FROM plugins WHERE name=?"
          )
          .get(name);
        assert.equal(row.status, "installed");
        assert.equal(row.enabled, 0);
        assert.equal(row.plugin_dir, join(server.home, ".omniroute/plugins", name));
        for (const file of ["plugin.json", "index.mjs"]) {
          assert.deepEqual(
            await readFile(join(row.plugin_dir, file)),
            await readFile(join("examples/plugins", name, file))
          );
        }
        delete row.plugin_dir;
        entries.push(row);
      } finally {
        db.close();
      }
    }
    assert.deepEqual(entries[0], entries[1]);
  }
  console.log("Paired bundled plugin files, disabled status and duplicate protection passed");
}

try {
  const rust = await start(true, [], { setup, release });
  const dirs = [join(rust.home, "reference"), join(rust.home, "data")];
  Object.assign(process.env, {
    HOME: rust.home,
    DATA_DIR: dirs[0],
    DISABLE_SQLITE_AUTO_BACKUP: "1",
    ARENA_ELO_SYNC_ENABLED: "false",
    OPENROUTER_PROVIDER_STATS_ENABLED: "false",
    OMNIROUTE_PLUGINS_DIR: join(dirs[0], "plugins"),
  });
  reset = (await import("../../src/lib/db/core.ts")).resetDbInstance;
  await installer(rust, dirs);
  await bundledPlugins(rust);
} finally {
  reset?.();
  await shutdown();
}
