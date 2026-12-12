// Compare only disposable requests in memory. Report field paths, never raw data.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { isDeepStrictEqual } from "node:util";
const expectedStatus = {
  "PUT /api/cloud/credentials/update": 404,
  "POST /api/system/version": 503,
  "GET /api/version-manager/check-update": 400,
  "POST /api/v1/issues/report": 202,
};
const rejected = new Set([
  "POST /api/oauth/[provider]/[action]",
  "POST /api/oauth/kiro/social-exchange",
  "POST /api/providers/[id]/refresh",
  "GET /api/usage/[connectionId]",
  "POST /api/pricing/sync",
  "POST /api/settings/proxy/test",
  "GET /api/skills/marketplace",
  "POST /api/skills/executions",
  "POST /api/sync/cloud",
  ...["start", "stop", "install", "restart"].map((action) => "POST /api/version-manager/" + action),
]);
export function compare([ts, rust], original = false) {
  assert.equal(ts.length, rust.length);
  const rows = [];
  for (const [i, a] of ts.entries()) {
    const b = rust[i],
      route = a.route;
    assert.equal(b.route, route);
    if (["POST /api/keys", "PATCH /api/settings"].includes(route)) continue;
    const invalidProvider = route.startsWith("POST /api/v1/providers/") && a.scenario === "invalid";
    const status = expectedStatus[route] ?? (rejected.has(route) || invalidProvider ? 400 : 200);
    const mime =
      route.endsWith("/mcp/sse") || a.scenario === "stream"
        ? "text/event-stream"
        : "application/json";
    assert.equal(a.scenario, b.scenario);
    assert.equal(b.status, status, route);
    assert.equal(b.mime, mime, route);
    const different = new Set();
    if (a.mime !== b.mime) different.add("headers");
    if (a.status !== b.status) different.add("status");
    if (a.terminal !== b.terminal) different.add("terminal");
    if (route.endsWith("/cancel")) {
      assert.equal(b.terminal, "cancelled");
      assert(["failed", "cancelled"].includes(a.terminal));
    }
    assert.deepEqual(a.headers, b.headers, route);
    if (route.endsWith("/mcp/sse")) assert(a.headers?.noCache, route);
    const changes = [];
    if (route === "GET /api/models/catalog") {
      assert.equal(Object.keys(a.v.catalog).length, 57);
      assert(isDeepStrictEqual(a.v, b.v), "Grouped catalog changed");
    } else if (route.endsWith("/reveal")) {
      assert.deepEqual(Object.keys(a.v).sort(), Object.keys(b.v).sort(), route);
    } else {
      diff(a.v, b.v, "", changes);
      if (a.v.authUrl && b.v.authUrl) {
        const params = (v) => {
          const url = new URL(v.authUrl);
          assert(url.searchParams.get("code_challenge") === v.codeChallenge);
          assert.equal(url.searchParams.get("code_challenge_method"), "S256");
          url.searchParams.delete("state");
          url.searchParams.delete("code_challenge");
          url.searchParams.sort();
          return url.href;
        };
        if (params(a.v) !== params(b.v)) changes.push("authUrl.parameters");
      }
    }
    changes.sort();
    if (changes.length) different.add(a.status >= 400 && b.status >= 400 ? "error-body" : "body");
    for (const { v, status } of [a, b]) {
      if (status >= 400) {
        assert(v.error || v.message, route);
        continue;
      }
      checkValue(route, v);
    }
    const row = { route, ts: a.status, rust: b.status, mime, changes, differences: [...different] };
    if (a.scenario) row.scenario = a.scenario;
    if (a.mime !== b.mime) row.mime = [a.mime, b.mime];
    if (a.terminal) row.terminal = [a.terminal, b.terminal];
    if (b.handler) row.handlerFixture = true;
    if (a.headers || b.headers) row.headers = [a.headers, b.headers];
    rows.push(row);
    if (different.size)
      console.log("difference", route, row.differences.join(","), changes.slice(0, 10).join(" "));
  }
  if (!original)
    assert.deepEqual(
      rows.filter((row) => row.differences.length),
      [],
      "Local API differences"
    );
  assert.equal(rows.length, 51);
  assert.equal(new Set(rows.map((item) => item.route)).size, 46);
  return rows;
}
function checkValue(route, v) {
  if (
    route.endsWith("/images/generations") ||
    route.endsWith("/music/generations") ||
    route.endsWith("/videos/generations")
  ) {
    assert.equal(v.data[0].b64_json, Buffer.from("fixture").toString("base64"));
    if (route.includes("/music/")) assert.equal(v.data[0].format, "wav");
    if (route.includes("/videos/")) assert.equal(v.data[0].format, "webp");
  }
  if (route.endsWith("/embeddings")) assert.deepEqual(v.data[0].embedding, [0.25, 0.75]);
  if (route.endsWith("/chat/completions")) assert.equal(v.choices[0].message.content, "fixture");
  if (route.endsWith("/moderations")) assert.equal(v.results[0].flagged, false);
  if (route.endsWith("/v1/search")) {
    assert.equal(v.results[0].title, "Fixture");
    assert.equal(v.results[0].url, "https://example.org/");
    assert.equal(v.cached, false);
    assert.equal(v.results[0].citation.provider, "serper-search");
    assert(Number.isFinite(Date.parse(v.results[0].citation.retrieved_at)));
  }
  if (route.endsWith("/cloud/auth")) {
    assert.equal(v.connections.length, 1);
    assert.equal(v.connections[0].hasApiKey, true);
    assert(!("apiKey" in v.connections[0]));
  }
  if (route === "GET /api/cloud/models/alias")
    assert.equal(v.aliases["stage-alias"], "bench/synthetic");
  if (route.endsWith("/cloud/model/resolve")) assert.equal(v.model, "synthetic");
  if (route.endsWith("/translator/send"))
    assert.equal(v.text ?? v.choices[0].message.content, "ok-fixture");
  if (route.endsWith("/oauth/[provider]/[action]") || route.endsWith("/social-authorize")) {
    const auth = new URL(v.authUrl);
    assert.equal(auth.protocol, "https:");
    assert(v.state && v.codeVerifier && v.codeChallenge);
    assert(auth.searchParams.get("state") === v.state, "OAuth state");
    assert(
      createHash("sha256").update(v.codeVerifier).digest("base64url") === v.codeChallenge,
      "OAuth challenge"
    );
  }
  if (route.endsWith("/translator/send") && v.usage)
    assert.deepEqual(v.usage, { prompt_tokens: 8, completion_tokens: 2, total_tokens: 10 });
  if (route.endsWith("/models/openrouter-catalog")) assert.equal(v.data[0].id, "example/model");
  if (route.endsWith("/tunnels/cloudflared")) assert.equal((v.status ?? v).running, false);
  if (route.endsWith("/issues/report")) assert(v.logged && !v.githubIssueCreated);
  if (route.endsWith("/restart")) assert.equal(v.status, "restarting");
  if (route.endsWith("/shutdown") || route.endsWith("/install")) assert.equal(v.success, true);
}
function diff(a, b, path, changes) {
  if (isDeepStrictEqual(a, b)) return;
  if (
    a != null &&
    b != null &&
    typeof a === "object" &&
    typeof b === "object" &&
    Array.isArray(a) === Array.isArray(b)
  ) {
    for (const key of new Set([...Object.keys(a), ...Object.keys(b)])) {
      diff(a[key], b[key], path ? path + "." + key : key, changes);
    }
    return;
  }
  // Dynamic IDs and timestamps differ by design. Compare presence and type.
  const field = path.split(".").at(-1);
  if (
    typeof a === typeof b &&
    a != null &&
    b != null &&
    [
      "id",
      "retrieved_at",
      "created",
      "requestId",
      "state",
      "authUrl",
      "codeVerifier",
      "codeChallenge",
      "cachedAt",
      "targetUrl",
      "provider",
      "response_time_ms",
      "upstream_latency_ms",
    ].includes(field)
  ) {
    if (field === "state" && path !== "state") changes.push(path);
    if (
      field === "provider" &&
      !(String(a).startsWith("openai-compatible-") && String(b).startsWith("openai-compatible-"))
    )
      changes.push(path);
    return;
  }
  changes.push(path);
}
