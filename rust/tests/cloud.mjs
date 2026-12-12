// Only disposable fixtures are used by this mock.
import assert from "node:assert/strict";
import { writeFile, mkdir, readFile } from "node:fs/promises";
import { join } from "node:path";
let writes = 0,
  deletes = 0,
  verifies = 0;
export async function serve(req, res) {
  const respond = (code, data) => {
    res.writeHead(code, { "content-type": "application/json" });
    res.end(JSON.stringify(data));
  };
  if (req.headers.authorization !== "Bearer test-cloud") return respond(401, {});
  if (/^\/cloud\/[a-z0-9]+\/v1\/verify$/.test(req.url) && req.method === "GET")
    return respond(++verifies === 1 ? 503 : 200, {});
  assert.match(req.url, /^\/cloud\/sync\/[a-z0-9]+$/);
  if (req.method === "DELETE") return respond(++deletes === 1 ? 502 : 200, {});
  assert.equal(req.method, "POST");
  let raw = "";
  for await (const chunk of req) raw += chunk;
  assert.doesNotMatch(
    raw,
    /"(apiKey|accessToken|refreshToken)":|upstream-test|sk-omni|test-cloud/i
  );
  const body = JSON.parse(raw);
  assert.equal(body.scope, "routing");
  assert.ok(body.combos.some((c) => c.name === "test-combo"));
  const id = body.providers[0].id;
  writes++;
  if (writes === 1) return respond(503, { error: "outage" });
  return respond(200, {
    success: true,
    changes: { providers: 1 },
    data: {
      providers: {
        [id]: {
          status: writes === 2 ? "active" : "expired",
          updatedAt:
            writes === 2 ? new Date(Date.now() + 60000).toISOString() : "2001-01-01T00:00:00Z",
        },
      },
    },
  });
}
export async function check({ request, root, cookie, data }) {
  const path = "/api/sync/cloud";
  const action = (op) =>
    fetch(root + path, {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify({ action: op }),
    });
  const states = await Promise.all(Array.from({ length: 12 }, () => request(path)));
  assert(states.every((state) => state.enabled === false));
  assert.equal((await fetch(root + path, { method: "POST" })).status, 401);
  assert.equal((await action("other")).status, 400);
  assert.equal((await action("enable")).status, 502);
  assert.equal((await request("/api/settings")).cloudEnabled, false);
  const enabled = await request(path, { action: "enable" });
  assert.equal(enabled.verified, true);
  assert.equal(enabled.applied, 1);
  assert.equal(verifies, 2);
  assert.equal((await request(path)).connected, true);
  assert.deepEqual(await request(path, { action: "sync" }), {
    success: true,
    message: "Synced successfully",
    changes: { providers: 1 },
  });
  // Stale updates must not replace the more recent local status.
  assert.equal(writes, 3);
  assert.equal((await request("/api/providers")).connections[0].testStatus, "active");
  assert.equal((await action("disable")).status, 502);
  assert.equal((await request("/api/settings")).cloudEnabled, true);
  const dir = join(data, ".claude");
  await mkdir(dir, { recursive: true });
  const file = join(dir, "settings.json");
  let before;
  try {
    before = await readFile(file, "utf8");
  } catch (e) {
    if (e.code !== "ENOENT") throw e;
  }
  const env = { ANTHROPIC_BASE_URL: enabled.cloudUrl, keep: "fixture" };
  await writeFile(file, JSON.stringify({ env }));
  assert.equal((await request(path, { action: "disable" })).localConfigUpdated, true);
  assert.deepEqual(JSON.parse(await readFile(file, "utf8")).env, {
    ...env,
    ANTHROPIC_BASE_URL: root,
  });
  assert.equal((await request(path)).enabled, false);
  if (before !== undefined) await writeFile(file, before);
  const version = await request("/api/system/version");
  assert.equal(version.channel, "source");
  assert.equal(version.autoUpdateSupported, false);
  assert.equal(
    (await fetch(root + "/api/system/version", { headers: { cookie }, method: "POST" })).status,
    503
  );
  console.log("Cloud sync and version contracts passed");
}
