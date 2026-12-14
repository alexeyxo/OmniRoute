// Exercise the TypeScript handlers with their own in-process broker identity and
// the native HTTP server with a separate, disposable identity.
import assert from "node:assert/strict";
import { createHash, randomUUID } from "node:crypto";
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { start, shutdown } from "./rust-server-fixture.mjs";
import { paired } from "./rust-evidence.mjs";
const sha = (b) => createHash("sha256").update(b).digest("hex");
const token = randomUUID();
const path = "/api/modality-bridge/video/";
const remote = "/api/v1/video-bridge/drilldown";
let cleanup;
try {
  const rust = await start(true, [], {
    setup(env) {
      env.OMNIROUTE_VIDEO_BROKER_TOKEN = token;
      env.OMNIROUTE_VIDEO_BRIDGE_DRILLDOWN_REMOTE_ENABLED = "true";
    },
  });
  Object.assign(process.env, {
    HOME: rust.home,
    API_KEY_SECRET: randomUUID(),
    DATA_DIR: join(rust.home, "ts"),
    DISABLE_SQLITE_AUTO_BACKUP: "1",
    OMNIROUTE_VIDEO_BRIDGE_DRILLDOWN_REMOTE_ENABLED: "true",
    ARENA_ELO_SYNC_ENABLED: "false",
    OPENROUTER_PROVIDER_STATS_ENABLED: "false",
  });
  const { createApiKey } = await import("../../src/lib/db/apiKeys.ts");
  const { resetDbInstance } = await import("../../src/lib/db/core.ts");
  const { flushPayloadTraffic } = await import("../../src/lib/db/proxyTraffic.ts");
  cleanup = () => {
    flushPayloadTraffic();
    resetDbInstance();
  };
  const { buildVideoBridgeBrokerHeaders } =
    await import("../../src/lib/guardrails/videoBridgeBrokerAuth.ts");
  const { AUTHZ_HEADER_PEER_LOCALITY } = await import("../../src/server/authz/headers.ts");
  const { POST: extract } =
    await import("../../src/app/api/modality-bridge/video/extract/route.ts");
  const { VideoDrilldownLifecycle } =
    await import("../../src/lib/guardrails/videoBridgeDrilldownLifecycle.ts");
  const { VideoDrilldownCache } = await import("../../src/lib/guardrails/videoBridgeDrilldown.ts");
  const { handleVideoBridgeDrilldownConsumerRequest: consume } =
    await import("../../src/app/api/v1/video-bridge/drilldown/route.ts");
  const reference = await createApiKey("video", randomUUID());
  const native = (await rust("/api/keys", "POST", { name: "video" })).value;
  const file = join(rust.home, "sample.mp4");
  execFileSync("ffmpeg", [
    "-v",
    "error",
    "-f",
    "lavfi",
    "-i",
    "testsrc2=s=64x48:r=8",
    "-t",
    "2",
    "-c:v",
    "mpeg4",
    "-movflags",
    "+faststart",
    file,
  ]);
  const bytes = await readFile(file);
  const broker = {
    cookie: rust.cookie,
    "x-omniroute-video-bridge-broker": token,
    "x-omniroute-video-bridge-principal": native.id,
  };
  const url = rust.base + path + "extract?frames=4";
  const headers = { "content-type": "application/octet-stream" };
  const ts = await extract(
    new Request(url, {
      method: "POST",
      body: bytes,
      headers: {
        ...headers,
        ...buildVideoBridgeBrokerHeaders(),
        [AUTHZ_HEADER_PEER_LOCALITY]: "loopback",
      },
    })
  );
  const rs = await fetch(url, { method: "POST", headers: { ...headers, ...broker }, body: bytes });
  assert.equal(ts.status, 200, "TS extract");
  assert.equal(rs.status, 200, "Rust extract");
  const [left, right] = await Promise.all([ts.json(), rs.json()]);
  const compact = (v) => JSON.parse(JSON.stringify(v, (k, x) => (k === "dataUri" ? sha(x) : x)));
  assert.equal(left.frames.length, 2);
  const payload = {
    durationSeconds: left.durationSeconds,
    frames: left.frames,
    derivation: { policy: "uniform", version: "1", parentContentHash: "sha256:" + sha(bytes) },
  };
  let ids;
  class RecordingCache extends VideoDrilldownCache {
    async put(principal, sessionId, videoRef, ...args) {
      ids = { sessionId, videoRef };
      return super.put(principal, sessionId, videoRef, ...args);
    }
  }
  const lifecycle = new VideoDrilldownLifecycle({
    cache: new RecordingCache({
      maxEntries: 64,
      maxEntriesPerPrincipal: 16,
      maxBytesPerPrincipal: 67108864,
      maxTotalBytes: 268435456,
      ttlMs: 600000,
    }),
  });
  const { handle } = await lifecycle.produce(reference.id, payload);
  const stored = await fetch(rust.base + path + "drilldown", {
    method: "POST",
    headers: { ...broker, "content-type": "application/json" },
    body: JSON.stringify({ ...ids, ...payload }),
  });
  assert.equal(stored.status, 201);
  const other = stored.headers.get("x-omniroute-video-drilldown");
  assert.ok(other);
  async function compare(method, query = "", status = 200) {
    const request = (h, key) =>
      new Request(rust.base + remote + "?handle=" + h + query, {
        method,
        headers: { authorization: "Bearer " + key },
      });
    const a = await consume(request(handle, reference.key), { lifecycle });
    const b = await fetch(request(other, native.key));
    assert.equal(a.status, status, "TS " + query);
    assert.equal(b.status, status, "Rust " + query);
    if (status !== 200) return;
    const page = async (res) => {
      const data = await res.json();
      if (data.derivation) {
        assert.ok(Math.abs(data.derivation.createdAt - Date.now()) < 60000);
        delete data.derivation.createdAt;
      }
      return compact(data);
    };
    assert.deepEqual(await page(b), await page(a));
    paired(method, remote, 200);
  }
  for (const q of [
    "",
    "&limit=1",
    "&page=1&limit=1",
    "&page=2&frames=1",
    "&variant=standard",
    "&variant=preview",
  ])
    await compare("GET", q);
  for (const q of ["&limit=9", "&limit=1&frames=1", "&page=0&page=1"]) await compare("GET", q, 400);
  await compare("DELETE");
  await compare("GET", "", 404);
  assert.deepEqual(compact(left), compact(right));
  paired("POST", path + "extract", 200);
  console.log(
    "Paired JPEG extraction, pagination, variants, deletion and post-delete checks passed"
  );
} finally {
  cleanup?.();
  await shutdown();
}
