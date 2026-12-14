import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { existsSync } from "node:fs";
export async function checkCatalog({ base, cookie, api }) {
  const { getCatalog } = await import("../../src/lib/agentSkills/catalog.ts");
  const list = await import("../../src/app/api/agent-skills/route.ts");
  const coverage = await import("../../src/app/api/agent-skills/coverage/route.ts");
  const item = await import("../../src/app/api/agent-skills/[id]/route.ts");
  const raw = await import("../../src/app/api/agent-skills/[id]/raw/route.ts");
  let compared = 0;
  async function both(handler, suffix = "", id) {
    const path = "agent-skills" + suffix;
    const ts = await handler.GET(new Request(base + "/api/" + path), {
      params: Promise.resolve({ id }),
    });
    const rust = await api(path, { headers: { cookie } });
    assert.equal(rust.status, ts.status, path);
    comparedResponses(ts, rust);
    assert.equal(rust.headers.get("content-type"), ts.headers.get("content-type"), path);
    if (handler === raw && ts.ok) {
      assert.equal(rust.headers.get("x-skill-source"), "filesystem");
      assert.equal(rust.headers.get("cache-control"), ts.headers.get("cache-control"));
      assert(Math.abs(Date.parse(rust.headers.get("x-skill-fetched-at")) - Date.now()) < 5000);
      assert.equal(await rust.text(), await ts.text(), path);
    } else {
      const left = await ts.json(),
        right = await rust.json();
      const a = left.coverage ?? left,
        b = right.coverage ?? right;
      if (a.generatedAt) {
        assert(Math.abs(Date.parse(a.generatedAt) - Date.parse(b.generatedAt)) < 5000);
        b.generatedAt = a.generatedAt;
      }
      assert.deepEqual(right, left, path);
    }
    compared++;
  }
  assert.equal((await api("agent-skills")).status, 401);
  for (const query of [
    "",
    "?category=api",
    "?category=cli",
    "?category=config",
    "?category=external",
    "?category=",
    "?category=api&category=cli",
    "?area=absent",
    "?area=" + encodeURIComponent(getCatalog()[0].area),
  ])
    await both(list, query);
  await both(coverage, "/coverage");
  await both(item, "/unknown", "unknown");
  await both(raw, "/unknown/raw", "unknown");
  for (const { id } of getCatalog()) {
    await both(item, "/" + id, id);
    if (existsSync("skills/" + id + "/SKILL.md")) await both(raw, "/" + id + "/raw", id);
  }
  // Every successful request uses dry-run. File changes are tested only under a private temp root.
  const { POST } = await import("../../src/app/api/agent-skills/generate/route.ts");
  const path = "agent-skills/generate";
  assert.equal((await api(path, { method: "POST", body: "{}" })).status, 401);
  for (const body of [
    "{",
    "null",
    "[]",
    "{}",
    '{"prune":true,"dryRun":true}',
    '{"onlyIds":["unknown"]}',
    '{"onlyIds":["omni-api-keys"]}',
    '{"onlyIds":[123]}',
    '{"dryRun":"false"}',
    '{"prune":1}',
  ]) {
    const options = {
      method: "POST",
      body,
      headers: { cookie, "content-type": "application/json" },
    };
    const ts = await POST(new Request(base + "/api/" + path, options));
    const rust = await api(path, options);
    assert.equal(rust.status, ts.status, body);
    comparedResponses(ts, rust);
    assert.deepEqual(await rust.json(), await ts.json(), body);
    compared++;
  }
  assert(compared > 100);
  console.log(compared + " paired agent skill checks including Markdown and coverage passed");
}
