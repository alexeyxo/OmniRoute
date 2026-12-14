import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { validate, version } from "uuid";

export async function checkPresets({ base, api, cookie }) {
  const root = "playground/presets";
  const list = await import("../../src/app/api/playground/presets/route.ts");
  const detail = await import("../../src/app/api/playground/presets/[id]/route.ts");
  let checks = 0;
  let ids;
  async function compare(method, path = "", body, status = 200, extra = {}) {
    const opts = {
      method,
      headers: { cookie, "Content-Type": "application/json", ...extra },
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const pair = path === "/:id" ? ids : [path.slice(1), path.slice(1)];
    const single = path.startsWith("/");
    const req = new Request(base + "/api/" + root + (single ? "/" + pair[0] : path), opts);
    const want = await (single ? detail : list)[method](req, {
      params: Promise.resolve({ id: pair[0] }),
    });
    const got = await api(root + (single ? "/" + pair[1] : path), opts);
    const label = method + " " + path;
    assert.equal(want.status, status, "TypeScript " + label);
    assert.equal(got.status, status, "Rust " + label);
    comparedResponses(want, got);
    for (const header of ["access-control-allow-methods", "access-control-allow-headers"])
      assert.equal(got.headers.get(header), want.headers.get(header), label);
    checks++;
    if (method === "OPTIONS" || status === 204) {
      assert.equal(await got.text(), await want.text());
      return;
    }
    const values = [await want.json(), await got.json()];
    if (status === 201) ids = values.map((v) => v.id);
    for (const [i, v] of values.entries()) {
      for (const item of v.presets ?? [v]) {
        if (item.id) {
          assert(validate(item.id) && version(item.id) === 4);
          assert.equal(item.id, ids[i]);
          assert(Number.isFinite(Date.parse(item.created_at)));
          item.id = "uuid";
          item.created_at = "timestamp";
        }
        if (item.error && ids) item.error.message = item.error.message.replace(ids[i], "uuid");
      }
    }
    assert.deepEqual(values[1], values[0]);
  }
  assert.equal((await api(root)).status, 401);
  await compare("OPTIONS");
  await compare("OPTIONS", "/invalid");
  await compare("GET");
  await compare("GET", "/invalid", undefined, 400);
  await compare("GET", "/58ea56c7-4c5f-4dff-81df-534bccf2d542", undefined, 404);
  for (const q of ["?limit=201&offset=-1", "?offset=bad", "?limit=0.5"])
    await compare("GET", q, undefined, 400);
  const valid = { name: "Test", endpoint: "chat", model: "fixture" };
  for (const body of [
    "{",
    {},
    null,
    { ...valid, name: "" },
    { ...valid, model: 5 },
    { ...valid, params: [] },
    { ...valid, name: "a".repeat(101) },
  ])
    await compare("POST", "", body, 400);
  await compare("POST", "", { ...valid, unknown: true }, 201);
  await compare("GET", "/:id");
  await compare("PUT", "/:id", { system: "hello", params: { temperature: 0, custom: [1, 2] } });
  await compare("PUT", "/:id", { name: "Updated" });
  await compare("PUT", "/:id", {});
  await compare("GET", "?offset=1");
  await compare("GET", "?limit=0");
  await compare("GET", "?limit=1&offset=1");
  await compare("PUT", "/:id", { system: null });
  await compare("PUT", "/:id", { name: null }, 400);
  await compare("GET");
  await compare("DELETE", "/:id", undefined, 204);
  await compare("GET", "/:id", undefined, 404);
  await compare("DELETE", "/:id", undefined, 404);
  await compare("GET");
  await compare("GET", "", undefined, 401, { authorization: "Bearer invalid-test-key" });
  console.log(checks, "playground preset responses match TypeScript");
}
