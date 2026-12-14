import assert from "node:assert/strict";
import { mkdir, copyFile, writeFile, readFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { compare } from "./compare.mjs";
import { services } from "./services.mjs";
const sides = [[], []];
export async function prepare({ env, tmp, ts, dir, upstream }) {
  await mkdir(join(tmp, "scripts"));
  await copyFile(join(dir, "scripts/dev/sync-env.mjs"), join(tmp, "scripts/sync-env.mjs"));
  await writeFile(
    join(tmp, ".env.example"),
    "# OAUTH PROVIDER CREDENTIALS\nFIXTURE_OAUTH_CLIENT_ID=example\n"
  );
  await writeFile(join(tmp, ".env"), "UNRELATED=preserve\n");
  await writeFile(join(tmp, "bin/npm"), "#!/bin/sh\nexit 1\n", { mode: 0o700 });
  const origin = "http://127.0.0.1:" + upstream;
  Object.assign(env, {
    OMNIROUTE_BASE_URL: "http://127.0.0.1:" + env.PORT,
    ALLOW_API_KEY_REVEAL: "true",
    CLAUDE_OAUTH_CLIENT_ID: "local-test",
    OMNIROUTE_ENV_DIR: tmp,
    CLOUD_URL: origin + "/cloud",
    FIXTURE_ORIGIN: origin,
    OMNIROUTE_OPENROUTER_CATALOG_URL: origin + "/fixture/openrouter.ai/api/v1/models",
  });
  if (ts) env.NODE_OPTIONS = '--require="' + resolve("rust/tests/stage-one/fixture.cjs") + '"';
}

export async function upstream(req, res) {
  const path = req.url;
  if (!path.startsWith("/fixture/") && !path.startsWith("/cloud") && !path.startsWith("/media/"))
    return false;

  req.resume();
  const bytes = Buffer.from("fixture");
  const file = { b64_json: bytes.toString("base64") };
  if (path.endsWith("/view")) {
    res.end(bytes);
    return true;
  }
  res.writeHead(200, { "content-type": "application/json" });
  res.end(JSON.stringify(fixtureResponse(path, file)));
  return true;
}
function fixtureResponse(path, file) {
  if (path.endsWith("/releases/latest")) return { tag_name: "v1.0.0", assets: [] };
  if (path.endsWith("/prompt")) return { prompt_id: "local" };
  if (path.includes("/history/"))
    return { local: { outputs: { 7: { images: [{ filename: "sample", type: "output" }] } } } };
  if (path.endsWith("/moderations"))
    return {
      id: "local",
      model: "omni-moderation-latest",
      results: [{ flagged: false, categories: { violence: false } }],
    };
  if (path.endsWith("/embeddings"))
    return {
      object: "list",
      model: "text-embedding-3-small",
      data: [{ index: 0, object: "embedding", embedding: [0.25, 0.75] }],
      usage: { prompt_tokens: 2, total_tokens: 2 },
    };
  if (path.endsWith("/chat/completions"))
    return {
      object: "chat.completion",
      id: "chatcmpl-local",
      model: "gpt-4o",
      created: 1700000000,
      choices: [
        {
          index: 0,
          message: { role: "assistant", content: "fixture" },
          finish_reason: "stop",
        },
      ],
      usage: { prompt_tokens: 2, completion_tokens: 1, total_tokens: 3 },
    };
  if (path.endsWith("/models")) return { data: [{ id: "example/model", name: "Fixture" }] };
  if (path.endsWith("/search"))
    return {
      organic: [
        {
          position: 1,
          title: "Fixture",
          link: "https://example.org/",
          snippet: "local result",
        },
      ],
    };
  const media = { ...file };
  if (path.includes("/music/")) media.format = "wav";
  if (path.includes("/videos/")) media.format = "webp";
  return { created: 1700000000, data: [media] };
}
export async function sample(ctx) {
  const { base, cookie, home, node, connection, native } = ctx;
  const checks = sides[Number(native)];
  const raw = async (method, path, body, headers = {}) =>
    fetch(base + path, {
      method,
      headers: { cookie, "content-type": "application/json", ...headers },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(9000),
      redirect: "manual",
    });
  const run = async (method, p, body, template = p.split("?")[0], headers = {}) => {
    const route = method + " /api/" + template;
    const r = await raw(method, "/api/" + p, body, headers);
    const v = await r.json();
    const tunnel = template === "tunnels/cloudflared" ? (v.status ?? v) : null;
    if (tunnel) {
      assert.equal(tunnel.targetUrl, base);
      assert.equal(tunnel.logPath, join(home, "data/cloudflared/quick-tunnel.log"));
      tunnel.logPath = "<home>/data/cloudflared/quick-tunnel.log";
    }
    if (template === "system/env/repair" && method === "POST" && r.ok) {
      assert(v.backupPath.startsWith(join(home, ".env.backup-")));
      assert.equal(await readFile(v.backupPath, "utf8"), "UNRELATED=preserve\n");
      v.backupPath = "<home>/.env.backup-<id>";
    }
    const mime = r.headers.get("content-type")?.split(";")[0];
    checks.push({ route, status: r.status, mime, v });
    return v;
  };
  const get = (...args) => run("GET", args[0], undefined, ...args.slice(1));
  const post = (...args) => run("POST", ...args);
  const key = await post("keys", { name: "disposable" });
  const auth = { authorization: "Bearer " + key.key };
  const revealed = await get("keys/" + key.id + "/reveal", "keys/[id]/reveal");
  assert(key.key && key.key === revealed.key);
  const alias = "stage-alias";
  await post("cloud/auth", {}, undefined, auth);
  await run("PUT", "cloud/models/alias", { model: "bench/synthetic", alias }, undefined, auth);
  await get("cloud/models/alias", undefined, auth);
  await post("cloud/model/resolve", { alias }, undefined, auth);
  await run(
    "PUT",
    "cloud/credentials/update",
    { provider: "fixture", credentials: { accessToken: "test-only" } },
    undefined,
    auth
  );
  await post("translator/send", {
    provider: node.id,
    body: { model: "synthetic", messages: [{ role: "user", content: "fixture" }], stream: false },
  });
  checks.at(-1).scenario = "json";
  const res = await raw("POST", "/api/translator/send", {
    provider: node.id,
    body: { model: "synthetic", messages: [{ role: "user", content: "fixture" }], stream: true },
  });
  const frames = (await res.text())
    .split(/\r?\n/)
    .filter((line) => line.startsWith("data:"))
    .map((line) => line.slice(5).trim());
  assert.equal(frames.pop(), "[DONE]");
  const chunks = frames.map((frame) => JSON.parse(frame));
  const deltas = chunks.map((c) => c.choices?.[0]?.delta?.content ?? "");
  const finish = chunks.at(-1).choices[0].finish_reason;
  assert.equal(finish, "stop");
  checks.push({
    route: "POST /api/translator/send",
    scenario: "stream",
    status: res.status,
    mime: res.headers.get("content-type").split(";")[0],
    v: { deltas, finish, text: deltas.join("") },
  });
  await get("models/catalog");
  await get("oauth/claude/authorize", "oauth/[provider]/[action]");
  await post("oauth/claude/exchange", {}, "oauth/[provider]/[action]");
  await get("oauth/kiro/social-authorize?provider=google");
  await post("oauth/kiro/social-exchange", {});
  await post("providers/" + connection.id + "/refresh", {}, "providers/[id]/refresh");
  await get("usage/" + connection.id, "usage/[connectionId]");
  await post("pricing/sync", { sources: ["invalid-source"] });
  await post("settings/proxy/test", {});
  await get("skills/marketplace?q=local");
  await post("skills/marketplace/install", {
    name: "fixture",
    description: "Local fixture",
    skillMdContent: "# Fixture\nLocal test",
  });
  await post("skills/executions", {});
  await post("sync/cloud", { action: "invalid" });
  await get("system/env/repair");
  await post("system/env/repair", {});
  const contents = await readFile(join(home, ".env"), "utf8");
  assert(contents.includes("UNRELATED=preserve"));
  if (native || !process.argv.includes("--original"))
    assert(contents.includes("FIXTURE_OAUTH_CLIENT_ID=example"));
  await get("system/version");
  await post("system/version", {});
  await get("tunnels/cloudflared");
  await post("tunnels/cloudflared", { action: "disable" });
  await post("v1/issues/report", { title: "isolated fixture" });
  await get("version-manager/check-update?tool=unknown");
  for (const action of ["install", "start", "stop", "restart"])
    await post("version-manager/" + action, {});
  for (const path of ["chat/completions", "embeddings", "images/generations"]) {
    await post("v1/providers/openai/" + path, {}, "v1/providers/[provider]/" + path);
    checks.at(-1).scenario = "invalid";
  }
  await services({ ...ctx, post, get, run, raw, checks });
  return {};
}

export async function lifecycle({ base, cookie, round, done, native }) {
  const path = round === 2 ? "/api/restart" : "/api/shutdown";
  const res = await fetch(base + path, {
    method: "POST",
    headers: { cookie },
    signal: AbortSignal.timeout(5000),
  });
  const v = await res.json();
  sides[Number(native)].push({
    route: "POST " + path,
    status: res.status,
    mime: res.headers.get("content-type").split(";")[0],
    v,
  });

  if (native && round === 2) {
    await delay(600);
    assert.equal((await fetch(base + "/api/auth/status", { headers: { cookie } })).status, 200);
  } else
    await Promise.race([
      done,
      delay(8000, null, { ref: false }).then(() => {
        throw Error("did not exit");
      }),
    ]);
}
export async function finish(info, out) {
  const rows = compare(sides, !info.overlay);
  const { binary, rev, buildId, start } = info;
  await writeFile(
    join(out, "stage-one.json"),
    JSON.stringify(
      { binary, rev, overlay: info.overlay, buildId, start, end: new Date().toISOString(), rows },
      null,
      2
    ) + "\n"
  );
  console.log("Stage one checks", rows.length);
}
