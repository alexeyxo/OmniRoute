import assert from "node:assert/strict";
import { comparedResponses } from "./rust-evidence.mjs";

// Only model labels stored in the two isolated settings databases.
export async function checkModelAliases({ base, api, cookie, dbs }) {
  const path = "cli-tools/antigravity-mitm/alias";
  const ref = await import("../../src/app/api/cli-tools/antigravity-mitm/alias/route.ts");
  async function compare(suffix, body, status = 200) {
    const method = body ? "PUT" : "GET";
    const options = {
      method,
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify(body),
    };
    const ts = await ref[method](new Request(base + "/api/" + path + suffix, options));
    const rs = await api(path + suffix, options);
    assert.equal(ts.status, status);
    assert.equal(rs.status, status);
    const value = await rs.json();
    assert.deepEqual(value, await ts.json());
    comparedResponses(ts, rs);
    return value.aliases;
  }
  const tool = "alias-fixture",
    suffix = "?tool=" + tool;
  try {
    for (const db of dbs)
      db.prepare("INSERT INTO key_value(namespace,key,value) VALUES ('mitmAlias',?,?)").run(
        tool,
        JSON.stringify({ legacy: " old/model " })
      );
    assert.deepEqual(await compare(suffix), { legacy: { model: "old/model" } });
    assert.deepEqual((await compare(""))[tool], { legacy: " old/model " });
    const saved = await compare("", {
      tool: " " + tool + " ",
      mappings: {
        draft: " small ",
        empty: " ",
        fast: { reasoningEffort: " Extra " },
        main: { model: " big ", reasoningEffort: "MAX", unknown: true },
      },
    });
    assert.deepEqual(saved, {
      draft: { model: "small" },
      fast: { reasoningEffort: "xhigh" },
      main: { model: "big", reasoningEffort: "max" },
    });
    for (const mappings of [
      { bad: { reasoningEffort: "unknown" } },
      { bad: 42 },
      { bad: { model: false } },
      null,
    ]) {
      await compare("", { tool, mappings }, 400);
      assert.deepEqual(await compare(suffix), saved);
    }
    assert.deepEqual(await compare("", { tool, mappings: {} }), {});
    assert.deepEqual(await compare(suffix), {});
    console.log(
      "Paired model alias settings, effort normalization, rejected writes and clearing passed"
    );
  } finally {
    for (const db of dbs)
      db.prepare("DELETE FROM key_value WHERE namespace='mitmAlias' AND key=?").run(tool);
  }
}
