// Exercise the same JPEG and digest through the real reference cache and the Rust HTTP handler.
import assert from "node:assert/strict";
import sharp from "sharp";
import { paired } from "./rust-evidence.mjs";

export async function compareVideoStore({ call, broker, origin }) {
  const api = await import("../../src/app/api/modality-bridge/video/drilldown/route.ts");
  const { buildVideoBridgeDrilldownHeaders } =
    await import("../../src/lib/guardrails/videoBridgeBrokerAuth.ts");
  const { AUTHZ_HEADER_PEER_LOCALITY } = await import("../../src/server/authz/headers.ts");
  const route = "modality-bridge/video/drilldown";
  const headers = {
    "content-type": "application/json",
    [AUTHZ_HEADER_PEER_LOCALITY]: "loopback",
    ...buildVideoBridgeDrilldownHeaders("fixture"),
  };
  const jpeg = await sharp({ create: { width: 64, height: 48, channels: 3, background: "black" } })
    .jpeg()
    .toBuffer();
  const frame = { dataUri: "data:image/jpeg;base64," + jpeg.toString("base64") };
  const draft = {
    sessionId: "fixture",
    videoRef: "sample",
    durationSeconds: 2,
    derivation: { policy: "uniform", version: "1", parentContentHash: "sha256:" + "a".repeat(64) },
    frames: [
      { ...frame, timestampSeconds: 1 },
      { ...frame, timestampSeconds: 0 },
    ],
  };
  async function check(method, status, query = "", body) {
    const ts = await api[method](
      new Request(origin + "/api/" + route + query, { method, headers, body: JSON.stringify(body) })
    );
    const rs = await call(route + query, method, body, broker);
    assert.equal(ts.status, status, method + " TS");
    assert.equal(rs.status, status, method + " Rust");
    if (status >= 400) return;
    const result = await Promise.all([ts.json(), rs.json()]);
    for (const row of result) {
      if (row.derivation) {
        assert.ok(Number.isSafeInteger(row.derivation.createdAt));
        delete row.derivation.createdAt;
      }
    }
    assert.deepEqual(result[1], result[0]);
    paired(method, "/api/" + route, status);
    return result[0];
  }
  const query = "?sessionId=fixture&videoRef=sample";
  await check("POST", 400, "", {
    ...draft,
    derivation: { ...draft.derivation, parentContentHash: "a".repeat(64) },
  });
  await check("POST", 201, "", draft);
  assert.deepEqual(
    (await check("GET", 200, query)).frames.map((f) => f.timestampSeconds),
    [0, 1]
  );
  assert.equal((await check("GET", 200, query + "&frames=1")).frames.length, 1);
  assert.equal((await check("DELETE", 200, "?sessionId=fixture")).removed, 1);
  await check("GET", 404, query);
}
