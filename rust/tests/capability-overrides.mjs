import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";

export async function checkOverrides({ base, api, headers, dbs, id, compare, realSingle }) {
  const path = "model-capability-overrides";
  const route = await import("../../src/app/api/model-capability-overrides/route.ts");
  assert.equal((await api(path)).status, 401);
  let checks = 0;
  async function both(method, body, status = 200) {
    const url = method === "DELETE" ? path + "?" + new URLSearchParams(body) : path;
    const opts = {
      method,
      headers,
      body:
        method === "PATCH" ? (typeof body === "string" ? body : JSON.stringify(body)) : undefined,
    };
    const reference = await route[method](new Request(base + "/api/" + url, opts));
    const rust = await api(url, opts);
    const a = await reference.json(),
      b = await rust.json();
    for (const [res, v] of [
      [reference, a],
      [rust, b],
    ]) {
      assert.equal(
        res.status,
        status,
        method + " " + JSON.stringify(body) + " " + JSON.stringify(v).slice(0, 140)
      );
      let last = Infinity;
      for (const row of v.overrides ?? []) {
        const ts = Date.parse(row.refreshedAt.replace(" ", "T") + "Z");
        assert(ts <= last && Math.abs(Date.now() - ts) < 60000);
        last = ts;
        delete row.refreshedAt;
      }
      // Timestamps have one-second resolution. Either side may cross the
      // boundary first, so check ordering before comparing by logical key.
      v.overrides?.sort((x, y) => (x.target + x.key).localeCompare(y.target + y.key));
    }
    assert.deepEqual(b, a);
    comparedResponses(reference, rust);
    checks++;
    return b;
  }
  const target = "test-catalog/chat";
  const queryModel = async () => {
    const url = "v1/models/" + target;
    const res = await realSingle.GET(new Request(base + "/api/" + url, { headers }), {
      params: Promise.resolve({ model: target.split("/") }),
    });
    return compare(res, await api(url, { headers }));
  };
  await both("GET");
  for (const body of [
    "{",
    null,
    {},
    { target: "bad", key: "vision", value: true },
    { target: "a", key: "vision", value: 1 },
    { target: id + "/chat", key: "max_output_tokens", value: 99 },
    { target, key: "max_input_tokens", value: 0 },
    { target, key: "context_length", value: "oops" },
    { target, key: "max_output_tokens", value: 1.25 },
    ...["low,low", "a", "high,,low", "high，low", ["high"]].map((value) => ({
      target,
      key: "reasoning_efforts",
      value,
    })),
  ]) {
    await both("PATCH", body, 400);
  }
  await both("DELETE", { key: "vision" }, 400);
  const edits = {
    context_length: "60000",
    max_input_tokens: 4022,
    max_output_tokens: 7100,
    tool_calling: "false",
    vision: false,
    attachment: false,
    structured_output: true,
    temperature: "true",
    reasoning_efforts: " LOW,\u200bHigh ",
  };
  for (const [key, value] of Object.entries(edits)) await both("PATCH", { target, key, value });
  await both("GET");
  await queryModel();
  const alias = await both("PATCH", { target: "cx/org/model", key: "vision", value: true });
  assert(alias.overrides.some((row) => row.target === "codex/org/model"));
  for (const db of dbs) {
    assert.equal(
      db
        .prepare("SELECT source FROM model_context_overrides WHERE provider=? AND model_id='chat'")
        .get(id).source,
      "manual"
    );
    assert.equal(
      db.prepare("SELECT count(*) n FROM model_capability_overrides WHERE provider=?").get(id).n,
      8
    );
  }
  await both("DELETE", { target: "codex/org/model", key: "vision" });
  await both("PATCH", { target, key: "max_output_tokens", value: 999 });
  await queryModel();
  for (const key of Object.keys(edits)) await both("DELETE", { target, key });
  assert.deepEqual((await both("GET")).overrides, []);
  await queryModel();
  console.log(checks + " paired capability override responses and public model projection passed");
}
