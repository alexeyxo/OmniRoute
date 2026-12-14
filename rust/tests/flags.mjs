import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";

export async function checkFlags({ api, cookie, base }) {
  const handlers = await import("../../src/app/api/settings/feature-flags/route.ts");
  const route = "settings/feature-flags";
  let checks = 0;
  const flags = async (body, status = 200, method = body === undefined ? "GET" : "PUT") => {
    const options = {
      method,
      headers: { "content-type": "application/json", cookie },
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const want = await handlers[method](new Request(base + "/api/" + route, options));
    const got = await api(route, options);
    const a = await want.json(),
      b = await got.json();
    assert.equal(
      want.status,
      status,
      "TypeScript " + method + " " + JSON.stringify(a).slice(0, 110)
    );
    assert.equal(got.status, status, "Rust " + method + " " + JSON.stringify(b).slice(0, 110));
    if (method === "GET") {
      assert.equal(b.flags.length, a.flags.length);
      for (const [i, f] of a.flags.entries()) assert.deepEqual(b.flags[i], f, f.key);
      assert.deepEqual(b.summary, a.summary);
    } else assert.deepEqual(b, a);
    comparedResponses(want, got);
    checks++;
    return b;
  };
  for (const method of ["GET", "PUT", "DELETE"]) {
    assert.equal((await api(route, { method })).status, 401);
  }
  const initial = await flags();
  for (const input of [
    "{",
    null,
    {},
    { key: "" },
    { key: "unknown" },
    { key: "AGENT_GUARD_MODE", value: true },
    { key: "UNPRICED_USAGE_BUDGET_POLICY", value: "invalid" },
  ])
    await flags(input, 400);
  const key = "REQUIRE_API_KEY";
  const models = () => fetch(base + "/v1/models");
  assert.equal((await models()).status, 200);
  await flags({ key, value: "yes" });
  assert.equal((await models()).status, 401);
  await flags({ key });
  assert.equal((await models()).status, 200);
  for (const [key, value] of [
    ["OMNIROUTE_CHAT_VIRTUAL_LANES", "true"],
    ["EXPOSE_CC_DISCOVERY_ALIASES", "false"],
    ["USAGE_LIMIT_IGNORE_UNPRICED", "1"],
    ["UNPRICED_USAGE_BUDGET_POLICY", "fail_closed"],
    ["UNPRICED_USAGE_BUDGET_POLICY", undefined],
    ["AGENT_GUARD_MODE", "monitor"],
  ]) {
    await flags({ key, value });
    await flags();
  }
  await flags(undefined, 200, "DELETE");
  assert.deepEqual(await flags(), initial);
  await flags({ key, value: "true" });
  await flags(undefined, 200, "DELETE");
  await flags(undefined, 200, "DELETE");
  assert.equal((await models()).status, 200);
  console.log(
    checks +
      " flag responses match TypeScript across " +
      initial.flags.length +
      " definitions, API key enforcement passed"
  );
}
