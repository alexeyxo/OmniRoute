import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import { SignJWT } from "jose";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";

export async function checkCompression({ base, api, cookie, data, refDb }) {
  let checks = 0;
  const rtk = "context/rtk/config";
  const jwt = await new SignJWT({ authenticated: true })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("1h")
    .sign(new TextEncoder().encode(process.env.JWT_SECRET));
  const compare = async (path, method = "GET", body, status = 200, id) => {
    const opts = {
      method,
      headers: { cookie, "Content-Type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    };
    const template = id ? path.replace("/" + id, "/[id]") : path;
    const handlers = await import("../../src/app/api/" + template + "/route.ts");
    const request = new Request(base + "/api/" + path, opts);
    if (path === rtk) request.headers.set("cookie", "auth_token=" + jwt);
    const want = await handlers[method](request, {
      params: Promise.resolve({ id }),
    });
    const got = await api(path, opts);
    comparedResponses(want, got);
    const expected = await want.json(),
      actual = await got.json();
    assert.equal(
      want.status,
      status,
      "TS " + method + " " + path + " " + JSON.stringify(expected).slice(0, 180)
    );
    assert.equal(
      got.status,
      want.status,
      "Rust " + method + " " + path + " " + JSON.stringify(actual).slice(0, 180)
    );
    // These databases have independent clocks and UUID generators.
    for (const response of [expected, actual]) {
      const entries = response.combos ?? response.assignments ?? [response];
      for (const entry of entries) {
        for (const k of ["createdAt", "updatedAt"])
          if (k in entry) {
            assert(Number.isFinite(Date.parse(entry[k])));
            entry[k] = "time";
          }
        if (response.assignments) {
          assert.match(entry.id, /^[0-9a-f-]{36}$/);
          entry.id = "uuid";
        }
      }
    }
    assert.deepEqual(actual, expected);
    checks++;
    return actual;
  };
  const config = "settings/compression",
    access = config + "/mcp-accessibility",
    root = "context/combos",
    def = root + "/default";
  for (const path of [
    config,
    "context/caveman/config",
    access,
    "compression/rules",
    config + "/rules",
    "compression/engines",
    "compression/language-packs",
    root,
    def,
    config + "/run-telemetry",
  ])
    await compare(path);
  await compare(config, "PUT", { memoizeCompressionResults: "true" }, 400);
  await compare(
    config,
    "PUT",
    { cacheMinutes: 0, memoizeCompressionResults: 1, enabled: "no" },
    400
  );
  await compare(config, "PUT", { memoizeCompressionResults: true });
  await compare(config);
  await compare(config, "PUT", { memoizeCompressionResults: false });
  const native = new DatabaseSync(join(data, "storage.sqlite"));
  try {
    for (const db of [native, refDb]) {
      db.exec(`INSERT INTO compression_run_telemetry(timestamp,tokens_before,tokens_after,output_styles,output_tokens)
      VALUES(1,120,70,'[{"id":"short"},{"id":"table"}]',10),(2,5,10,'broken',9)`);
    }
  } finally {
    native.close();
  }
  await compare(config + "/run-telemetry");
  await compare(access, "PUT", { enabled: false, maxTextChars: 900 });
  await compare(access, "PUT", { collapseThreshold: 8, maxTextChars: 20 });
  await compare(access);
  for (const method of ["GET", "PUT"]) assert.equal((await api(rtk, { method })).status, 401);
  const initial = await compare(rtk);
  const limits = { rawOutputMaxFiles: 79, rawOutputMaxAgeDays: 13, rawOutputMaxBytes: 3024 };
  const updated = await compare(rtk, "PUT", {
    ...limits,
    enabled: true,
    intensity: "aggressive",
    enabledFilters: ["rust", "rust", "json"],
    maxLinesPerResult: 0,
    enableGrouping: true,
    groupingThreshold: 2,
  });
  assert.deepEqual(updated, {
    ...initial,
    ...limits,
    enabled: true,
    intensity: "aggressive",
    enabledFilters: ["rust", "rust", "json"],
    maxLinesPerResult: 0,
    enableGrouping: true,
    groupingThreshold: 2,
  });
  await compare(config);
  const retained = await compare(rtk, "PUT", {
    disabledFilters: ["other"],
    rawOutputRetention: "failures",
  });
  assert.deepEqual(retained, {
    ...updated,
    disabledFilters: ["other"],
    rawOutputRetention: "failures",
  });
  for (const patch of [
    null,
    [],
    { enabled: "yes" },
    { rawOutputMaxBytes: 1023 },
    { rawOutputMaxFiles: 0, rawOutputMaxAgeDays: 3651 },
    { intensity: "none", rawOutputRetention: "bad" },
    { maxCharsPerResult: 3.1 },
    { groupingThreshold: 101 },
    { extra: 1 },
    { maxLinesPerResult: -1, enabled: null, other: 1, more: true, enabledFilters: [false, 2] },
  ])
    await compare(rtk, "PUT", patch, 400);
  for (const malformed of ["", "{"]) {
    const got = await api(rtk, {
      method: "PUT",
      headers: { cookie, "content-type": "application/json" },
      body: malformed,
    });
    assert.equal(got.status, 400);
    assert.deepEqual(await got.json(), { error: "Invalid JSON body" });
  }
  assert.deepEqual(await compare(rtk), retained);
  await compare(rtk, "PUT", {
    rawOutputMaxAgeDays: 3650,
    rawOutputMaxFiles: 10000000,
    maxCharsPerResult: 1000000,
    enableRenderers: true,
  });
  assert.deepEqual(await compare(rtk, "PUT", initial), initial);
  await compare(config, "PUT", { enabled: true, cacheMinutes: 10 });
  await compare(def);
  await compare("context/caveman/config", "PUT", {
    engines: { caveman: { enabled: false }, rtk: { enabled: true, level: "standard" } },
  });
  await compare(config);
  await compare(def);
  for (const method of ["PUT", "POST"]) await compare(def, method, {}, 410);
  const id = "compact",
    path = root + "/" + id;
  await compare(
    root,
    "POST",
    { id, name: "  Compact  ", languagePacks: ["en", "ru", "en"], pipeline: [{ engine: "lite" }] },
    201
  );
  await compare(path, "GET", undefined, 200, id);
  await compare(path, "PUT", { description: "code", isDefault: true }, 200, id);
  await compare(root);
  await compare(path, "DELETE", undefined, 404, id);
  await compare(
    path + "/assignments",
    "PUT",
    { routingComboIds: [" route-b ", "route-a", "route-a"] },
    200,
    id
  );
  await compare(path + "/assignments", "GET", undefined, 200, id);
  await compare(
    root + "/default-caveman/assignments",
    "PUT",
    { routingComboIds: ["route-b"] },
    200,
    "default-caveman"
  );
  await compare(path + "/assignments", "GET", undefined, 200, id);
  await compare(root + "/default-caveman", "PUT", { isDefault: true }, 200, "default-caveman");
  await compare(path, "DELETE", undefined, 200, id);
  await compare(path, "GET", undefined, 404, id);
  await compare(path + "/assignments", "GET", undefined, 404, id);
  await compare(root);
  console.log(checks, "compression responses match TypeScript");
}
