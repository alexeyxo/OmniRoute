// Paired HTTP through isolated servers. Reopen the reference to avoid its catalog cache.
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";
import { createHash } from "node:crypto";
import { readFile } from "node:fs/promises";
import { start, local, shutdown } from "./rust-server-fixture.mjs";
import { paired } from "./rust-evidence.mjs";
import { prepare } from "../../rust/tests/stage-one/index.mjs";

const errors = [];
let checks = 0;
async function servers() {
  const result = [];
  for (const native of [false, true]) {
    result.push(
      await start(native, ["headroom"], {
        media: true,
        setup: async (env, tmp) => {
          await prepare({
            env,
            tmp,
            dir: process.cwd(),
            upstream: new URL(local).port,
            ts: !native,
          });
          env.OFFLINE_RELEASES = "1";
          env.OPENCODE_SERVER_URL = local;
          env.OPENCODE_SERVER_BIN = join(tmp, "bin", "headroom");
        },
      })
    );
  }
  return result;
}

function compare(sides) {
  return async function request(path, body, options = {}) {
    const {
      method = body === undefined ? "GET" : "POST",
      template = path.split("?")[0],
      status = 200,
      normalize = (v) => v,
      headers,
    } = options;
    const route = "/api/" + template;
    try {
      const responses = await Promise.all(
        sides.map((send, i) =>
          send("/api/" + path, method, typeof body === "function" ? body(i) : body, headers?.[i])
        )
      );
      const [ts, rs] = responses;
      assert.deepEqual(
        responses.map((x) => x.status),
        [status, status],
        JSON.stringify(responses.map((x) => x.status))
      );
      assert.equal(ts.mime, rs.mime);
      const [a, b] = responses.map((res, i) => normalize(res.value, sides[i], i));
      assert.deepEqual(b, a);
      paired(method, route, status);
      checks++;
      return responses.map((x) => x.value);
    } catch (e) {
      errors.push(method + " " + route);
      console.error(
        method,
        route,
        e.code ?? e.name,
        e.stack?.split("\n").find((line) => line.trim().startsWith("at "))
      );
    }
  };
}
const catalog = (value) => {
  assert.equal(value.object, "list");
  return value.data.map(({ created, ...item }) => {
    assert.ok(Number.isInteger(created) && created > 0);
    return item;
  });
};
async function catalogs(request, active) {
  for (const path of [
    "embeddings",
    "multimodal-embeddings",
    "images/generations",
    "videos/generations",
    "music/generations",
  ]) {
    const out = await request("v1/" + path, undefined, { normalize: catalog });
    if (out) assert.equal(out[0].data.length > 0, active || path === "videos/generations", path);
  }
}
const normalize = (value, send) =>
  JSON.parse(
    JSON.stringify(value).replaceAll(send.home, "<home>").replaceAll(send.base, "<origin>")
  );
function media(v) {
  assert.ok(v.data[0].b64_json === Buffer.from("fixture").toString("base64"));
  assert.ok(Number.isInteger(v.created));
  return { ...v, created: 0 };
}
function seed(send, native) {
  const db = new DatabaseSync(join(send.home, "data/storage.sqlite"));
  try {
    for (const provider of ["openai", "comfyui", "serper-search", "firecrawl"]) {
      if (native && ["openai", "comfyui"].includes(provider))
        db.prepare(
          "INSERT INTO provider_nodes(id,type,name,prefix,api_type,base_url,created_at,updated_at) VALUES(?,'openai-compatible',?,?,'chat',?,datetime('now'),datetime('now'))"
        ).run(provider, provider, provider, local + "/media");
      db.prepare(
        "INSERT INTO provider_connections(id,provider,name,auth_type,api_key,created_at,updated_at) VALUES(?,?,?,'apikey','test-only',datetime('now'),datetime('now'))"
      ).run("local-" + provider, provider, "Mock " + provider);
    }
  } finally {
    db.close();
  }
}

async function operations(sides, request) {
  await request("openapi/spec");
  await request("docs");
  await request(
    "openapi/try",
    { method: "GET", path: "/api/models/alias" },
    {
      normalize: (v) => {
        assert.ok(v.latencyMs >= 0);
        assert.equal(v.status, 200);
        assert.match(v.contentType, /application\/json/);
        return { status: v.status, statusText: v.statusText, body: v.body };
      },
    }
  );
  await request("settings/proxies/egress", undefined, {
    normalize: (v) => {
      const { windowStart, windowEnd, ...summary } = v.summary;
      assert.equal(Date.parse(windowEnd) - Date.parse(windowStart), 86400000);
      return { ...v, summary };
    },
  });
  for (const path of ["tunnels/cloudflared", "tunnels/tailscale", "tunnels/tailscale/check"])
    await request(path, undefined, { normalize });
  await request("tunnels/cloudflared", { action: "disable" }, { normalize });
  await request("github-skills?query=local");
  await request("skills/skillssh?q=demo");
  await request("v1/providers/suggested-models?sortBy=likes&limit=1");
  await request("dahl/tokens", {});
  await request(
    "system/env/repair",
    {},
    {
      normalize: (v, send) => {
        assert.ok(v.backupPath.startsWith(join(send.home, ".env.backup-")));
        return { ...v, backupPath: "backup" };
      },
    }
  );
  for (const send of sides) {
    assert.equal(
      await readFile(join(send.home, ".env"), "utf8").then((s) =>
        s.includes("FIXTURE_OAUTH_CLIENT_ID=example")
      ),
      true
    );
  }
  await request("version-manager/check-update?tool=unknown", undefined, { status: 400 });
  for (const action of ["install", "start", "stop", "restart"])
    await request("version-manager/" + action, {}, { status: 400 });
  await request(
    "system/version",
    {},
    {
      status: 503,
      normalize: (v, _send, i) => {
        assert.equal(v.error, i ? "Update source unavailable" : "Could not reach npm registry");
        return { success: v.success };
      },
    }
  );
  await request("v1/issues/report", { title: "isolated fixture" }, { status: 202 });
  await request(
    "settings/proxy/test",
    {},
    {
      status: 400,
      normalize: ({ requestId, ...v }) => {
        assert.match(requestId, /^[a-f0-9-]{36}$/);
        return v;
      },
    }
  );
  await request("skills/executions", {}, { status: 400 });
  await request("sync/cloud", { action: "invalid" }, { status: 400 });
  await request(
    "oauth/claude/exchange",
    {},
    { template: "oauth/[provider]/[action]", status: 400 }
  );
  await request("oauth/kiro/social-exchange", {}, { status: 400 });
  const grants = await request("oauth/kiro/social-authorize?provider=google");
  if (grants)
    await request("oauth/kiro/social-exchange", (i) => ({
      deviceCode: grants[i].deviceCode,
      provider: "google",
    }));
  await request("oauth/kiro/import", {}, { status: 400 });
  await request("oauth/claude/authorize", undefined, {
    template: "oauth/[provider]/[action]",
    normalize: (v) => {
      const url = new URL(v.authUrl);
      assert.equal(url.searchParams.get("state"), v.state);
      assert.equal(url.searchParams.get("code_challenge"), v.codeChallenge);
      assert.equal(
        createHash("sha256").update(v.codeVerifier).digest("base64url"),
        v.codeChallenge
      );
      url.searchParams.delete("state");
      url.searchParams.delete("code_challenge");
      url.searchParams.sort();
      return { url: url.href, keys: Object.keys(v).sort() };
    },
  });
  await request("sync/cloud", undefined, {
    normalize: (v) => {
      assert.equal(v.enabled, false);
      return { enabled: v.enabled };
    },
  });
  await request("sync/initialize", {});
  await request("sync/initialize");
  await request("sync/initialize", {});
  await request(
    "settings",
    { headroomUrl: local },
    { method: "PATCH", normalize: (v) => v.headroomUrl }
  );
  for (const op of ["status", "start", "stop", "status"]) {
    const out = await request("services/opencode-server/" + op, op === "status" ? undefined : {});
    if (out) {
      assert.equal(out[0].managed, false);
      assert.equal(out[0].state, "running");
    }
  }
  await request("headroom/status", undefined, { normalize });
  await request("headroom/start", {});
  await request("headroom/stop", {}, { status: 409 });
  const headers = [],
    nodes = [];
  for (const send of sides) {
    const { node } = (
      await send("/api/provider-nodes", "POST", {
        prefix: "bench",
        name: "Bench",
        apiType: "chat",
        baseUrl: local + "/v1",
      })
    ).value;
    const { connection } = (
      await send("/api/providers", "POST", { provider: node.id, name: "Mock", apiKey: "test-only" })
    ).value;
    const { key } = (await send("/api/keys", "POST", { name: "cloud" })).value;
    assert.ok(key && connection.id);
    headers.push({ authorization: "Bearer " + key });
    nodes.push(node.id);
  }
  const alias = { model: "bench/synthetic", alias: "stage-alias" };
  await request(
    "cloud/auth",
    {},
    {
      headers,
      normalize: (v, _send, i) => {
        assert.equal(v.connections.length, 1);
        const c = v.connections[0];
        assert.equal(c.provider, nodes[i]);
        assert.equal(c.hasApiKey, true);
        for (const key of ["apiKey", "accessToken", "refreshToken"]) assert.ok(!c[key]);
        return {
          modelAliases: v.modelAliases,
          authType: c.authType,
          isActive: c.isActive,
          hasApiKey: c.hasApiKey,
        };
      },
    }
  );
  await request("cloud/models/alias", alias, { method: "PUT", headers });
  const aliases = await request("cloud/models/alias", undefined, { headers });
  if (aliases) assert.equal(aliases[0].aliases[alias.alias], alias.model);
  await request("cloud/model/resolve", { alias: alias.alias }, { headers });
  await request(
    "cloud/credentials/update",
    { provider: "fixture", credentials: { accessToken: "test-only" } },
    { method: "PUT", headers, status: 404 }
  );
  const streamBody = {
    model: "bench/synthetic",
    messages: [{ role: "user", content: "usage-stream-test" }],
    stream: true,
    stream_options: { include_usage: true },
  };
  const stream = (value) => {
    const lines = value
      .split(/\r?\n/)
      .filter((x) => x.startsWith("data:"))
      .map((x) => x.slice(5).trim());
    assert.equal(lines.pop(), "[DONE]");
    const frames = lines.map((x) => JSON.parse(x));
    const text = frames
      .flatMap((x) => x.choices)
      .map((c) => c.delta?.content || "")
      .join("");
    assert.equal(text, "fixture");
    const usage = frames.findLast((x) => x.usage)?.usage;
    assert.equal(usage?.total_tokens, 3);
    return {
      text,
      input: usage.prompt_tokens,
      output: usage.completion_tokens,
      total: usage.total_tokens,
    };
  };
  await request("v1/chat/completions", streamBody, { normalize: stream });
  await request(
    "translator/send",
    (i) => ({ provider: nodes[i], body: { ...streamBody, model: "synthetic" } }),
    { normalize: stream }
  );
  await request("translator/send", (i) => ({
    provider: nodes[i],
    body: { model: "synthetic", messages: [{ role: "user", content: "fixture" }], stream: false },
  }));
  await request("usage/missing", undefined, { template: "usage/[connectionId]", status: 404 });
  await request(
    "v1/responses/compact",
    { model: "bench/synthetic", input: "test" },
    { template: "v1/responses/[...path]" }
  );
  await request("logs/console?component=fixture-does-not-exist&limit=1");
}
try {
  const first = await servers(),
    request = compare(first);
  await catalogs(request, false);
  await operations(first, request);
  const active = await servers();
  active.forEach((send, i) => seed(send, !!i));
  const api = compare(active);
  await catalogs(api, true);
  for (const [path, body] of [
    ["images/generations", { model: "openai/dall-e-3", prompt: "fixture" }],
    ["music/generations", { model: "comfyui/stable-audio-open", prompt: "fixture" }],
    ["videos/generations", { model: "comfyui/animatediff", prompt: "fixture" }],
  ])
    await api("v1/" + path, body, { normalize: media });
  await api("v1/moderations", { model: "openai/omni-moderation-latest", input: "fixture" });
  await api("v1/multimodal-embeddings", {
    model: "openai/text-embedding-3-small",
    input: "fixture",
  });
  for (const [path, body] of [
    [
      "chat/completions",
      { model: "gpt-4o", messages: [{ role: "user", content: "fixture" }], stream: false },
    ],
    ["embeddings", { model: "text-embedding-3-small", input: "fixture" }],
    ["images/generations", { model: "dall-e-3", prompt: "fixture" }],
  ]) {
    const template = "v1/providers/[provider]/" + path;
    await api("v1/providers/openai/" + path, body, {
      template,
      normalize: path.startsWith("images") ? media : undefined,
    });
  }
  await api(
    "v1/search",
    { query: "local fixture", provider: "serper-search", max_results: 1 },
    {
      normalize: (v) => {
        assert.equal(v.results[0].title, "Fixture");
        assert.ok(Number.isFinite(Date.parse(v.results[0].citation.retrieved_at)));
        assert.match(v.id, /^search-[a-f0-9-]{36}$/);
        return JSON.parse(
          JSON.stringify({ ...v, id: "search" }, (k, x) =>
            ["retrieved_at", "response_time_ms", "upstream_latency_ms"].includes(k) ? typeof x : x
          )
        );
      },
    }
  );
  await api("v1/web/fetch", { provider: "firecrawl", url: "https://example.org/" });
  assert.deepEqual(errors, []);
  console.log(checks, "paired media and administration scenarios");
} finally {
  await shutdown();
}
