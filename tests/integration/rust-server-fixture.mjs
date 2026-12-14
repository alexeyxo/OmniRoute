// Run real HTTP through both production routers on fresh stores. No provider credentials.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import {
  copyFile,
  readdir,
  symlink,
  mkdir,
  mkdtemp,
  rm,
  realpath,
  writeFile,
} from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { trackRust } from "./rust-evidence.mjs";
import { upstream } from "../../rust/tests/stage-one/index.mjs";

const temp = await realpath(await mkdtemp(join(tmpdir(), "omni-contracts-")));
const services = [],
  token = () => randomBytes(32).toString("hex"),
  password = token();
const listen = async (server) => {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server.address().port;
};
let modelReads = 0;
const fixture = createServer(async (req, res) => {
  if (req.url === "/" || req.url === "/ask" || req.url.startsWith("/v1/tasks")) {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    res.writeHead(200, { "content-type": "application/json" });
    if (req.url === "/")
      return res.end(
        JSON.stringify({ authenticated: req.headers.authorization === "Bearer local-obsidian" })
      );
    if (req.url === "/ask") return res.end(JSON.stringify({ text: "reply", pending: null }));
    const task = {
      id: "leaf",
      status: "done",
      spec: { prompt: "task" },
      manifest: { summary: "ready" },
    };
    if (req.url === "/v1/tasks" && req.method === "POST" && !JSON.parse(raw).spec?.prompt)
      task.id = null;
    return res.end(JSON.stringify(req.url === "/v1/tasks" && req.method === "GET" ? [task] : task));
  }
  const endpoint = req.url.split("?")[0].replace(/^\/fixture\//, "/");
  const samples = {
    "/global/health": { healthy: true, version: "1.4.0" },
    "/prod.us-east-1.auth.desktop.kiro.dev/oauth/device/authorization": {
      verificationUriComplete: "https://example.org/verify",
      deviceCode: "local-code",
      userCode: "fixture",
      expiresInMilliseconds: 240000,
      intervalInMilliseconds: 6000,
    },
    "/prod.us-east-1.auth.desktop.kiro.dev/oauth/device/poll": { status: "authorization_pending" },
    "/huggingface.co/api/models": [
      { id: "demo/a", downloads: 8, likes: 1 },
      { id: "demo/b", downloads: 2, likes: 10 },
    ],
    "/skills.sh/api/search": {
      skills: [
        {
          id: "fixture/demo/test",
          skillId: "test",
          name: "test",
          installs: 9,
          source: "fixture/demo",
        },
      ],
    },
    "/inference.dahl.global/tokens": { available_tokens: 17, token: "fixture-only" },
    "/api.github.com/search/repositories": { items: [], total_count: 0 },
    "/api.firecrawl.dev/v2/scrape": {
      success: true,
      data: {
        markdown: "fixture page",
        links: ["https://example.org/"],
        metadata: { title: "Test" },
      },
    },
  };
  if (Object.hasOwn(samples, endpoint)) {
    req.resume();
    res.writeHead(200, { "content-type": "application/json" });
    return res.end(JSON.stringify(samples[endpoint]));
  }
  if (req.url.endsWith("/models")) modelReads++;
  if (req.url === "/v1/chat/completions") {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    if (raw.includes("omni_validation_")) {
      const reply = (v) => {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify(v));
      };
      const request = JSON.parse(raw),
        nonce = request.messages[0].content.split(": ").at(-1);
      const message = {
        role: "assistant",
        content: request.messages.length === 1 ? nonce : request.messages.at(-2).content,
      };
      if (request.tools) {
        message.content = null;
        message.tool_calls = [
          {
            type: "function",
            id: "fixture-call",
            function: { name: "omniroute_validation_echo", arguments: JSON.stringify({ nonce }) },
          },
        ];
      }
      return reply({
        id: crypto.randomUUID(),
        model: request.model,
        choices: [{ index: 0, message, finish_reason: request.tools ? "tool_calls" : "stop" }],
      });
    }
    if (raw.includes("usage-stream-test")) {
      res.writeHead(200, { "content-type": "text/event-stream" });
      for (const [choices, usage] of [
        [[{ index: 0, delta: { role: "assistant", content: "fixture" }, finish_reason: null }]],
        [[{ index: 0, delta: {}, finish_reason: "stop" }]],
        [[], { prompt_tokens: 2, completion_tokens: 1, total_tokens: 3 }],
      ]) {
        const line =
          "data: " +
          JSON.stringify({
            object: "chat.completion.chunk",
            id: "chatcmpl-stream",
            created: 1700000000,
            model: "synthetic",
            choices,
            usage,
          }) +
          "\n\n";
        res.write(line.slice(0, 16));
        res.write(line.slice(16));
      }
      return res.end("data: [DONE]\n\n");
    }
    if (raw.includes("stream-split-test")) {
      res.writeHead(200, { "Content-Type": "text/event-stream" });
      const event = (delta, finish_reason = null) =>
        "data: " +
        JSON.stringify({
          id: "chatcmpl-split",
          object: "chat.completion.chunk",
          created: 1700000000,
          model: "synthetic",
          choices: [{ index: 0, delta, finish_reason }],
        }) +
        "\r\n\r\n";
      const frame = Buffer.from(event({ role: "assistant", content: "Прив" }));
      const split = frame.indexOf("П") + 1;
      res.write(frame.subarray(0, split));
      await delay(10);
      res.write(frame.subarray(split));
      res.write(event({ content: "ет" }));
      res.write(event({}, "stop"));
      res.end("data: [DONE]\n\n");
      return;
    }
  }
  if (await upstream(req, res)) return;
  if (req.url.endsWith("/audio/speech")) {
    req.resume();
    res.writeHead(200, { "content-type": "audio/mpeg" });
    return res.end("sample");
  }
  if (req.url.endsWith("/audio/transcriptions") || req.url.endsWith("/rerank")) {
    req.resume();
    res.writeHead(200, { "content-type": "application/json" });
    return res.end(
      JSON.stringify(
        req.url.endsWith("rerank")
          ? { results: [{ index: 0, relevance_score: 0.95 }] }
          : { text: "transcript" }
      )
    );
  }
  req.url = "/fixture" + req.url;
  await upstream(req, res);
});
const local = "http://127.0.0.1:" + (await listen(fixture));
async function start(native, commands = [], { media = false, setup } = {}) {
  const dir = await mkdtemp(join(temp, native ? "native-" : "reference-"));
  const bin = join(dir, "bin");
  await mkdir(bin);
  for (const command of commands)
    await writeFile(join(bin, command), "#!/bin/sh\necho 1.0.0\n", { mode: 0o755 });
  const probe = createServer(),
    port = String(await listen(probe));
  await new Promise((done) => probe.close(done));
  const origin = "http://127.0.0.1:" + port;
  const env = {
    PATH: bin + ":" + process.env.PATH,
    HOME: dir,
    TMPDIR: dir,
    DATA_DIR: join(dir, "data"),
    HOSTNAME: "127.0.0.1",
    API_HOST: "127.0.0.1",
    PORT: port,
    API_PORT: port,
    OMNIROUTE_UI: resolve("target/dashboard"),
    INITIAL_PASSWORD: password,
    JWT_SECRET: token(),
    STORAGE_ENCRYPTION_KEY: token(),
    ...(commands.length
      ? {
          CONDUCTOR_HUB_URL: local,
          CONDUCTOR_SPOKESPERSON_URL: local,
          CONDUCTOR_HUB_TOKEN: "hub-test",
          CONDUCTOR_ORCHESTRATOR_TOKEN: "writer",
          OBSERVABILITY_METRICS_ENDPOINT_ENABLED: "true",
          OBSERVABILITY_METRICS_ENDPOINT_PASSWORD: "fixture-metrics",
          ALLOW_API_KEY_REVEAL: "true",
          QUOTA_SELF_PANEL: "true",
          PROXY_POOL_EGRESS_OBSERVATION: "true",
        }
      : {}),
    REQUIRE_API_KEY: "false",
    NEXT_TELEMETRY_DISABLED: "1",
    ARENA_ELO_SYNC_ENABLED: "false",
    OPENROUTER_PROVIDER_STATS_ENABLED: "false",
    DISABLE_SQLITE_AUTO_BACKUP: "true",
    NODE_ENV: "production",
    FIXTURE_ORIGIN: local,
    OMNIROUTE_OPENROUTER_CATALOG_URL: local + "/fixture/openrouter.ai/api/v1/models",
    OMNIROUTE_BASE_URL: origin,
  };
  if (!native) env.NODE_OPTIONS = '--require="' + resolve("rust/tests/stage-one/fixture.cjs") + '"';
  if (setup) await setup(env, dir);
  if (native && media) {
    env.MEDIA_FIXTURE_PORT = new URL(local).port;
    env.ROUTE_FIXTURE_PORT = port;
  }
  let entry = resolve(".build/next/standalone/server-ws.mjs");
  if (!native && media) {
    // Next changes cwd to the entrypoint directory. Keep .env and its backups isolated.
    const root = resolve(process.env.REFERENCE_BUNDLE || ".build/next/standalone");
    for (const name of await readdir(root)) {
      if (name === "bin" || name.startsWith(".env")) continue;
      const src = join(root, name),
        dst = join(dir, name);
      if (["server.js", "server-ws.mjs"].includes(name)) await copyFile(src, dst);
      else await symlink(src, dst);
    }
    entry = join(dir, "server-ws.mjs");
  }
  const cmd =
    native && media
      ? [resolve("target/debug/examples/routes")]
      : native
        ? [resolve(process.env.RUST_BINARY || "target/debug/omniroute"), "--server"]
        : [process.execPath, entry];
  if (process.platform === "darwin")
    cmd.unshift("/usr/bin/sandbox-exec", "-f", resolve("rust/tests/stage-one/network.sb"));
  const child = spawn(cmd[0], cmd.slice(1), { env, cwd: dir, stdio: "ignore" });
  const done = once(child, "exit");
  services.push(async () => {
    if (child.exitCode === null && child.signalCode === null) child.kill();
    await done;
  });
  if (native) trackRust(origin);
  let cookie = "";
  async function request(path, method, body, extra = {}) {
    const headers = method === "OPTIONS" ? { origin } : { cookie };
    if (method === "OPTIONS") headers["access-control-request-method"] = "POST";
    if (body !== undefined && !(body instanceof FormData))
      headers["content-type"] = "application/json";
    const r = await fetch(origin + path, {
      method,
      headers: { ...headers, ...extra },
      body: body instanceof FormData ? body : JSON.stringify(body),
      redirect: "manual",
      signal: AbortSignal.timeout(12000),
    });
    const mime = r.headers.get("content-type")?.split(";")[0] ?? "";
    const text = await r.text();
    const value = text && mime.includes("json") ? JSON.parse(text) : text;
    if (method === "GET" && ["/api/models/catalog", "/api/models/alias"].includes(path)) {
      assert.match(value.catalogVersion, /^model-metadata-v1:.+$/);
      assert.equal(r.headers.get("x-model-catalog-version"), value.catalogVersion);
    }
    if (method === "POST" && path === "/api/keys" && r.status === 201)
      assert.match(r.headers.get("cache-control"), /no-store/);
    const destination = r.headers.get("location");
    const target = destination && new URL(destination, origin);
    const location =
      target && target.port === port && ["127.0.0.1", "localhost"].includes(target.hostname)
        ? target.pathname + target.search + target.hash
        : destination;
    const cors =
      method === "OPTIONS"
        ? ["origin", "methods", "headers", "credentials"].map((k) =>
            r.headers.get("access-control-allow-" + k)?.replace(origin, "<origin>")
          )
        : null;
    if (path === "/api/auth/login") cookie = r.headers.get("set-cookie")?.split(";")[0];
    return { status: r.status, mime, value, location, cors };
  }
  for (let i = 0; i < 140; i++) {
    assert.equal(child.exitCode, null, "Startup failed " + native);
    const ready = await request("/api/settings/require-login", "GET").catch(() => null);
    if (ready?.status === 200) break;
    await delay(120);
  }
  const auth = await request("/api/auth/login", "POST", { password });
  assert.ok(cookie && auth.status === 200, "login " + native + " " + auth.status);
  return Object.assign(request, { base: origin, home: dir, cookie, password });
}
export { start, local, modelReads };
export async function shutdown() {
  await Promise.all(services.map((stop) => stop()));
  fixture.closeAllConnections();
  fixture.close();
  await rm(temp, { recursive: true, force: true });
}
