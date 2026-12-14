import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { readFile, writeFile, copyFile, mkdir, realpath } from "node:fs/promises";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { isDeepStrictEqual } from "node:util";
import { prepareUpgrade, upgrade } from "./upgrade.mjs";
import * as baseStage from "./index.mjs";
const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");
const asset =
  "CLIProxyAPI_1.0.0_" +
  process.platform +
  "_" +
  (process.arch === "arm64" ? "arm64" : "amd64") +
  ".tar.gz";
const sides = [[], []];
let archive;
const requests = [];
export async function prepare(ctx) {
  await baseStage.prepare(ctx);
  if (ctx.round === 2) return prepareUpgrade(ctx);
  return prepareRelease(ctx);
}
export async function prepareRelease({ env, tmp, dir, ts, info }) {
  env.CLIPROXYAPI_PORT ??= "8317";
  env.OMNIROUTE_PROXY_ECHO_URL = env.FIXTURE_ORIGIN + "/fixture/api.ipify.org/";
  const version = JSON.parse(await readFile(join(dir, "package.json"), "utf8")).version;
  await writeFile(
    join(tmp, "bin/npm"),
    '#!/bin/sh\n[ "$1" = info ] || exit 1\necho \'"' + version + "\"'\n",
    { mode: 0o700 }
  );
  // Exercise the actual loopback health probe without starting a real provider.
  await writeFile(
    join(tmp, "cli-proxy-api"),
    `#!${process.execPath}
const port=Number(require("node:fs").readFileSync(process.argv.at(-1),"utf8").match(/port: (\\d+)/)[1]);
require("node:http").createServer((req,res)=>{res.writeHead(req.url==="/healthz"?200:404);res.end()}).listen(port,"127.0.0.1");
setTimeout(()=>process.exit(0),60000);
`,
    { mode: 0o700 }
  );
  archive = execFileSync("tar", ["-czf", "-", "cli-proxy-api"], {
    cwd: tmp,
    env: { ...env, COPYFILE_DISABLE: "1" },
  });
  requests.length = 0;
  if (ts) {
    env.PAIRED_TEST = "1";
    return;
  }
  const build = execFileSync(
    "cargo",
    ["test", "--lib", "--no-run", "--locked", "--message-format=json"],
    { encoding: "utf8", maxBuffer: 8 * 1024 * 1024 }
  );
  const runner = build
    .trim()
    .split("\n")
    .map((r) => JSON.parse(r))
    .find((r) => r.target?.name === "omniroute" && r.profile?.test && r.executable);
  assert(runner);
  info.testBinary = digest(await readFile(runner.executable));
  const executable = join(tmp, "omniroute");
  await copyFile(runner.executable, executable);
  await mkdir(join(tmp, "dashboard"));
  await writeFile(join(tmp, "dashboard/index.html"), "fixture");
  env.OMNIROUTE_UPDATE_VERSION = (await readFile("rust/Cargo.toml", "utf8")).match(
    /^version\s*=\s*"([^"]+)"/m
  )[1];
  env.OMNIROUTE_UPDATE_PACKAGE = join(tmp, "fixture.tar.gz");
  await writeFile(env.OMNIROUTE_UPDATE_PACKAGE, archive);
  env.OMNIROUTE_UPDATE_SHA256 = digest(await readFile(env.OMNIROUTE_UPDATE_PACKAGE));
  return { executable, args: ["--ignored", "--exact", "paired::fixture_server", "--nocapture"] };
}
export async function upstream(req, res) {
  const url = new URL(req.url, "http://localhost");
  const path = url.pathname;
  if (!path.startsWith("/fixture/") && !path.startsWith("/cloud/")) return false;
  requests.push(req.method + " " + path);
  req.resume();
  let data;
  if (path.endsWith("/fixture/example/main/skills/demo/SKILL.md")) {
    res.end("# Demo document");
    return true;
  }
  if (path.includes("registry.npmjs.org/omniroute")) {
    const version = JSON.parse(await readFile("package.json", "utf8")).version;
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify({ version, "dist-tags": { latest: version } }));
    return true;
  }
  if (path.endsWith("/" + asset)) {
    res.end(archive);
    return true;
  }
  if (path.endsWith("/checksums.txt")) {
    res.end(digest(archive) + "  " + asset + "\n");
    return true;
  }
  if (path.includes("/CLIProxyAPI/releases/"))
    data = {
      tag_name: "v1.0.0",
      assets: [
        {
          name: asset,
          size: archive.length,
          browser_download_url:
            "https://github.com/router-for-me/CLIProxyAPI/releases/download/v1.0.0/" + asset,
        },
      ],
    };
  else if (path.endsWith("/oauth/device/authorization"))
    data = {
      deviceCode: "fixture",
      userCode: "local",
      verificationUriComplete: "https://example.org/verify",
    };
  else if (path.includes("kiro.dev/"))
    data = {
      accessToken: "synthetic-kiro",
      refreshToken: "synthetic-renew",
      expiresIn: 3600,
      profileArn: "example",
    };
  else if (path.endsWith("/oauth/token"))
    data = {
      access_token: "synthetic-access",
      refresh_token: "synthetic-renew",
      expires_in: 3600,
      token_type: "Bearer",
    };
  else if (path.endsWith("/oauth/usage"))
    data = {
      five_hour: { utilization: 25, resets_at: "2030-01-01T00:00:00.000Z" },
      seven_day: { utilization: 10, resets_at: "2030-01-02T00:00:00.000Z" },
    };
  else if (path.endsWith("/skills/search"))
    data = { skills: [{ name: "fixture", description: "Local fixture" }] };
  else if (path.endsWith("/model_prices_and_context_window.json"))
    data = {
      "openai/image-test": {
        mode: "image_generation",
        litellm_provider: "openai",
        input_cost_per_image: 0.03,
      },
      "example/ocr": { mode: "ocr", litellm_provider: "example", annotation_cost_per_page: 0.05 },
      "example/embedding": {
        mode: "embedding",
        litellm_provider: "example",
        input_cost_per_token: 0.0000001,
      },
      "gpt-4o": {
        mode: "chat",
        litellm_provider: "openai",
        input_cost_per_token: 0.000001,
        output_cost_per_token: 0.000002,
      },
    };
  else if (path.startsWith("/fixture/api.ipify.org")) data = { ip: "192.0.2.42" };
  else if (path.startsWith("/cloud/")) data = { success: true, changes: [] };
  else data = {};
  res.writeHead(200, { "content-type": "application/json" });
  res.end(JSON.stringify(data));
  return true;
}
export async function sample({ base, cookie, home, native, upstream }) {
  const rows = sides[Number(native)];
  const historical = !native && process.argv.includes("--original");
  const run = async (method, path, body, template = path.split("?")[0], headers = {}) => {
    const route = method + " /api/" + template;
    const r = await fetch(base + "/api/" + path, {
      method,
      headers: { cookie, "content-type": "application/json", ...headers },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(13000),
    });
    const v = await r.json();

    if (
      !["keys", "oauth/claude/authorize", "oauth/kiro/social-authorize?provider=google"].includes(
        path
      )
    )
      rows.push({ route, status: r.status, mime: r.headers.get("content-type").split(";")[0], v });
    return v;
  };
  const post = (path, ...args) => run("POST", path, ...args);
  const get = (path, template) => run("GET", path, undefined, template);
  const alias = "cli-tools/antigravity-mitm/alias";
  assert.deepEqual(await get(alias + "?tool=demo"), { aliases: {} });
  await run("PUT", alias, { tool: " demo ", mappings: { a: "  example/model ", b: "   " } });
  assert.deepEqual(await get(alias + "?tool=demo"), { aliases: { a: { model: "example/model" } } });
  assert.deepEqual(await get(alias), { aliases: { demo: { a: { model: "example/model" } } } });
  await run("PUT", alias, { tool: "demo", mappings: { a: 42 } });
  assert.deepEqual(await get(alias + "?tool=demo"), { aliases: { a: { model: "example/model" } } });
  const key = await post("keys", { name: "disposable" });
  const db = new DatabaseSync(join(home, "data/storage.sqlite"));
  try {
    const put = db.prepare(
      "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('settings',?,?)"
    );
    put.run("skillsEnabled", "true");
    put.run("skillsmpApiKey", JSON.stringify("test-only"));
    db.prepare(
      "INSERT INTO skills(id,api_key_id,name,version,schema,handler,enabled) VALUES ('test-skill',?,'save','1.0.0','{}','file_write',1)"
    ).run(key.id);
    const skill = await post("skills/executions", {
      skillName: "save",
      apiKeyId: key.id,
      input: { path: "sample.txt", content: "hello мир" },
      sessionId: "local",
    });
    if (!historical) assert.equal(skill.execution?.status, "success");
    if (skill.execution?.status === "success") {
      assert.equal(skill.execution.output.bytesWritten, 12);
      assert.equal(skill.execution.apiKeyId, key.id);
      assert.equal(skill.execution.output.context, key.id);
      assert.equal(
        await readFile(
          join(home, "data/skills/workspaces", digest(key.id).slice(0, 24), "sample.txt"),
          "utf8"
        ),
        "hello мир"
      );
      assert.equal(
        db.prepare("select status from skill_executions where id=?").get(skill.execution.id).status,
        "success"
      );
    }
    assert.equal((await get("skills/marketplace?q=fixture")).skills[0].name, "fixture");
    const oauth = await get("oauth/claude/authorize");
    const grant = await post(
      "oauth/claude/exchange",
      {
        code: "synthetic",
        redirectUri: oauth.redirectUri,
        codeVerifier: oauth.codeVerifier,
        state: oauth.state,
      },
      "oauth/[provider]/[action]"
    );
    const id = grant.connection?.id;
    assert(id && grant.success && grant.connection.provider === "claude");
    const state = db.prepare(
      "select access_token,refresh_token from provider_connections where id=?"
    );
    assert(state.get(id).refresh_token);
    const refresh = await post("providers/" + id + "/refresh", {}, "providers/[id]/refresh");
    assert.equal(refresh.connectionId, id);
    assert.equal(refresh.success, true);
    assert(Date.parse(refresh.expiresAt) > Date.parse(refresh.refreshedAt));
    assert.equal(
      (await get("usage/" + id, "usage/[connectionId]")).quotas["session (5h)"].remaining,
      75
    );
    const before = state.get(id).access_token;
    await run(
      "PUT",
      "cloud/credentials/update",
      { provider: "claude", credentials: { accessToken: "synthetic-update" } },
      undefined,
      { authorization: "Bearer " + key.key }
    );
    assert.notEqual(state.get(id).access_token, before);
    const social = await get("oauth/kiro/social-authorize?provider=google");
    const login = await post("oauth/kiro/social-exchange", {
      deviceCode: social.deviceCode,
      provider: "google",
    });
    const imported = await post("oauth/kiro/import", { refreshToken: "aorAAAAAG-test-only" });
    for (const item of [login, imported]) {
      assert.equal(item.connection.provider, "kiro");
      const saved = state.get(item.connection.id);
      assert(saved.refresh_token && saved.access_token);
    }
    const prices = await post("pricing/sync", { sources: ["litellm"], dryRun: true });
    assert.deepEqual(prices.data.openai["gpt-4o"], { input: 1, output: 2, mode: "chat" });
    await post("sync/cloud", { action: "sync" });
    const proxy = await post("settings/proxy/test", {
      proxy: { type: "http", host: "127.0.0.1", port: Number(new URL(upstream).port) },
    });
    assert.equal(proxy.publicIp, "192.0.2.42");
    assert.equal(proxy.proxyUrl, upstream);
    const current = await post("system/version", {});
    assert.equal(current.success, false);
    assert.equal(current.current, current.latest);
    assert.match(current.error, /Already on latest version/);
    const tool = "cliproxyapi";
    assert.deepEqual(await get("version-manager/check-update?tool=" + tool), {
      current: null,
      latest: "1.0.0",
      updateAvailable: false,
    });
    const install = await post("version-manager/install", { tool, version: "1.0.0" });
    assert.equal(install.installedVersion, "1.0.0");
    assert((await realpath(join(install.installPath, "cliproxyapi"))).startsWith(home + "/"));
    assert.deepEqual(
      await readFile(join(install.installPath, "cliproxyapi")),
      await readFile(join(home, "cli-proxy-api"))
    );
    const start = await post("version-manager/start", { tool });
    assert.equal(start.success, true);
    assert(start.pid > 1);
    process.kill(start.pid, 0);
    const again = await post("version-manager/restart", { tool });
    assert(again.pid > 1 && start.pid !== again.pid);
    process.kill(again.pid, 0);
    assert.throws(() => process.kill(start.pid, 0), { code: "ESRCH" });
    await post("version-manager/stop", { tool });
    assert.throws(() => process.kill(again.pid, 0), { code: "ESRCH" });
    for (const service of [
      "/oauth/usage",
      "/skills/search",
      "/refreshToken",
      "/checksums.txt",
      "/" + asset,
      "/api.ipify.org",
      "/cloud/sync/",
    ])
      assert(
        requests.some((path) => path.includes(service)),
        service
      );
    assert(requests.filter((path) => path.endsWith("/oauth/token")).length >= 3);
  } finally {
    db.close();
  }
}
const upgrades = [];
export async function lifecycle(ctx) {
  upgrades.push(await upgrade(ctx));
}
// Validate dynamic values before comparing the complete JSON tree. Preserve
// shape and type. No response bodies, provider secrets or identifiers in reports.
function stable(k, v) {
  if (v === null) return v;
  if (["id", "connectionId", "apiKeyId", "context"].includes(k)) {
    assert.match(v, /^[a-f0-9-]{36}$/i);
    return "<id>";
  }
  if (["createdAt", "expiresAt", "refreshedAt"].includes(k)) {
    assert(Number.isFinite(Date.parse(v)));
    return "<time>";
  }
  if (["pid", "durationMs", "latency", "latencyMs"].includes(k)) {
    assert(Number.isInteger(v) && v >= 0);
    return 0;
  }
  if (k === "binaryPath" || k === "installPath") return "<verified executable>";
  return v;
}
export async function finish(info, out) {
  const [ts, rust] = sides;
  assert.equal(ts.length, 23);
  assert.equal(rust.length, ts.length);
  const rows = ts.map((a, i) => {
    const b = rust[i],
      { route } = a;
    assert.equal(b.route, route);
    assert.equal(a.mime, "application/json");
    assert.equal(b.mime, a.mime);
    assert.equal(b.status, i === 4 ? 400 : 200, route);
    if (i === 4) assert(b.v.error.details[0].field === "mappings.a");
    else if (route.endsWith("/system/version")) assert.equal(b.v.success, false);
    else if (
      (route.startsWith("POST ") && !route.endsWith("skills/executions")) ||
      route.startsWith("PUT ")
    )
      assert.equal(b.v.success, true, route);
    const left = JSON.parse(JSON.stringify(a.v, stable)),
      right = JSON.parse(JSON.stringify(b.v, stable));
    const differences = [];
    if (a.status !== b.status) differences.push("status");
    if (!isDeepStrictEqual(left, right)) differences.push("body");
    if (info.overlay) {
      assert.equal(a.status, b.status, route);
      assert.deepEqual(left, right, route);
    }
    return {
      route,
      ts: a.status,
      rust: b.status,
      mime: a.mime,
      fields: Object.keys(right).sort(),
      differences,
    };
  });
  assert.equal(new Set(rows.map((r) => r.route)).size, 19);
  assert.equal(upgrades.length, 2);
  assert.equal(upgrades[0].target, upgrades[1].target);
  if (info.overlay) assert.deepEqual(upgrades[0], upgrades[1]);
  const { binary, testBinary, rev, buildId, overlay, start } = info;
  const result = {
    binary,
    testBinary,
    rev,
    buildId,
    overlay,
    start,
    end: new Date().toISOString(),
    rows,
    upgrade: {
      route: "POST /api/system/version",
      ts: upgrades[0],
      rust: upgrades[1],
      sameTransport: upgrades[0].mime === upgrades[1].mime,
    },
  };
  await writeFile(join(out, "positive.json"), JSON.stringify(result, null, 2) + "\n");
  console.log(
    "Paired JSON cases",
    rows.length,
    "differences",
    rows.filter((r) => r.differences.length).length,
    "update transports",
    upgrades.map((u) => u.mime)
  );
}
