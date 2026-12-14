import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
const path = "settings/reasoning-routing-rules";
export async function checkReasoning({ base, api, cookie, dbs }) {
  const ids = new Map();
  const apiKeyId = randomUUID();
  const comboId = randomUUID();
  const combo = {
    id: comboId,
    name: "routing-combo",
    models: ["openai/gpt-4o", "cx/gpt-5.2"],
    isActive: true,
  };
  for (const db of dbs)
    db.prepare(
      "INSERT INTO combos(id,name,data,created_at,updated_at) VALUES(?,?,?,datetime('now'),datetime('now'))"
    ).run(comboId, combo.name, JSON.stringify(combo));
  let checks = 0;
  function normalize(value, other) {
    if (Array.isArray(value)) return value.map((item, i) => normalize(item, other?.[i]));
    if (value && typeof value === "object")
      return Object.fromEntries(
        Object.entries(value).map(([k, v]) => {
          if (["createdAt", "updatedAt"].includes(k)) {
            assert(Math.abs(Date.parse(v) - Date.parse(other?.[k])) < 10000, k + " " + other?.[k]);
            return [k, other[k]];
          }
          return [k, normalize(v, other?.[k])];
        })
      );
    return ids.get(value) ?? value;
  }
  async function both(method, id = "", body, status = 200) {
    const folder = id ? (id === "simulate" ? "/simulate" : "/[id]") : "";
    const handler = await import("../../src/app/api/" + path + folder + "/route.ts");
    const opts = {
      method,
      body: JSON.stringify(body),
      headers: { cookie, "content-type": "application/json" },
    };
    const ref = await handler[method](
      new Request(base + "/api/" + path + (id ? "/" + id : ""), opts),
      { params: Promise.resolve({ id }) }
    );
    const rust = await api(path + (id ? "/" + (ids.get(id) ?? id) : ""), opts);
    comparedResponses(ref, rust);
    const [a, b] = await Promise.all(
      [ref, rust].map(async (res) => {
        const text = await res.text();
        assert.equal(
          res.status,
          status,
          method + " " + id + " " + opts.body + " " + text.slice(0, 300)
        );
        return JSON.parse(text);
      })
    );
    if (status === 201) {
      assert.match(b.rule.id, /^[0-9a-f-]{36}$/);
      ids.set(a.rule.id, b.rule.id);
    }
    try {
      assert.deepEqual(b, normalize(a, b));
    } catch (e) {
      console.error("pair", method, id, opts.body);
      throw e;
    }
    checks++;
    return a.rule?.id;
  }
  const simulate = (body, status) => both("POST", "simulate", body, status);
  const add = (body, status = 201) => both("POST", "", body, status);
  const model = "rules/model";
  const rule = { name: " Sample ", scope: "global" };
  for (const db of dbs)
    db.prepare(
      "INSERT INTO api_keys(id,name,key,created_at,allowed_models) VALUES(?,'Reasoning','reasoning-local',datetime('now'),?)"
    ).run(apiKeyId, JSON.stringify([model]));
  try {
    await both("GET");
    for (const method of ["GET", "DELETE", "PATCH"])
      await both(method, "gone", method === "PATCH" ? { name: "test" } : undefined, 404);
    for (const input of [
      {},
      { ...rule, scope: "connection", targetKind: "model" },
      { ...rule, scope: "combo", comboId: "gone" },
      { ...rule, scope: "apiKey", apiKeyId: "gone" },
      { ...rule, effortMode: "force" },
      { ...rule, targetKind: "combo", targetComboId: "gone" },
      { ...rule, budgetAction: "set", targetEffort: "none" },
      { ...rule, priority: 1000001 },
      { ...rule, requestTags: [" "] },
      { ...rule, sourceEffort: "invalid" },
    ])
      await add(input, 400);
    await simulate({ model, apiKeyId: "missing" }, 404);
    await simulate({ model, effort: "invalid" }, 400);
    await simulate({ model });
    const global = await add({
      ...rule,
      priority: "10",
      effortMode: "default",
      targetEffort: "medium",
    });
    await both("GET", global);
    await both("PATCH", global, {}, 400);
    await both("PATCH", global, { targetKind: "model" }, 400);
    for (const effort of ["any", "missing", "low", "high", "signal", "none", "max", "ultra"])
      await simulate({ model, effort });
    await simulate({ model, thinkingBudgetTokens: 4096 });
    for (const item of ["cx/gpt-5.2", "cc/claude-sonnet-4", "openai/gpt-4o", "foo/bar", "my-model"])
      await simulate({ model: item });
    await simulate({ model: "gpt-5.2", transport: "codex-ws" });
    const match = await add({
      ...rule,
      scope: "model",
      modelPattern: "rules/*",
      targetKind: "model",
      targetModel: "openai/gpt-4o",
      requestTags: [" Blue ", "blue", "Red"],
      tagMatchMode: "all",
      priority: -1,
      effortMode: "force",
      targetEffort: "high",
    });
    await both("GET", match);
    await simulate({ model, requestTags: ["blue"] });
    await simulate({ model, requestTags: ["red", "BLUE"], apiKeyId });
    await simulate({ model, requestTags: ["red", "blue"], transport: "codex-ws" });
    await both("PATCH", match, {
      budgetAction: "set",
      budgetTokens: "2048",
      tagMatchMode: "any",
      targetModel: "rules/other",
    });
    await simulate({ model, requestTags: ["red"] });
    const key = await add({
      ...rule,
      scope: "apiKey",
      apiKeyId,
      priority: -5,
      sourceEffort: "low",
      effortMode: "force",
      targetEffort: "none",
    });
    await simulate({ model, requestTags: ["red"], apiKeyId, effort: "low" });
    await both("PATCH", key, { enabled: false });
    await simulate({ model, requestTags: ["red"], apiKeyId, effort: "low" });
    await both("GET");
    const group = await add({
      ...rule,
      scope: "combo",
      comboId,
      priority: 3,
      effortMode: "force",
      targetEffort: "high",
      targetKind: "combo",
      targetComboId: comboId,
    });
    await simulate({ model: combo.name });
    await simulate({ model: combo.name, transport: "codex-ws" });
    await both("PATCH", group, { scope: "model", modelPattern: "rules/model" });
    await simulate({ model });
    for (const id of [global, match, key, group]) await both("DELETE", id);
    await simulate({ model });
  } finally {
    for (const db of dbs) db.prepare("DELETE FROM combos WHERE id=?").run(comboId);
    for (const db of dbs) db.prepare("DELETE FROM api_keys WHERE id=?").run(apiKeyId);
  }
  console.log(checks + " paired reasoning routing requests");
}

export async function checkReasoningDispatch({
  headers,
  api,
  base,
  create,
  received,
  connectionId,
}) {
  const { id: apiKeyId, key } = await create("keys", {
    name: "Reasoning dispatch",
    allowedModels: ["rules/model", "rules/other", "openai/gpt-4o"],
  });
  const source = {
    model: "rules/model",
    messages: [{ role: "user", content: "reasoning-route" }],
    reasoning_effort: "low",
    metadata: { tags: ["reasoning"] },
  };
  async function send(body = source, status = 200) {
    const length = received.length;
    const r = await fetch(base + "/v1/chat/completions", {
      method: "POST",
      headers: { authorization: "Bearer " + key, "content-type": "application/json" },
      body: JSON.stringify(body),
    });
    const text = await r.text();
    assert.equal(r.status, status, text);
    assert.equal(received.length, length + (status === 200 ? 1 : 0));
    if (status === 200) return received.pop();
    return text;
  }
  const { rule } = await create(path, {
    name: "Reasoning test",
    scope: "apiKey",
    apiKeyId,
    sourceEffort: "low",
    targetKind: "model",
    targetModel: "rules/other",
    requestTags: ["reasoning"],
    effortMode: "force",
    targetEffort: "high",
    budgetAction: "set",
    budgetTokens: 3000,
  });
  const patch = async (input) => {
    const r = await api(path + "/" + rule.id, {
      method: "PATCH",
      headers,
      body: JSON.stringify(input),
    });
    assert.equal(r.status, 200, await r.text());
  };
  const del = async (id) =>
    assert.equal((await api(path + "/" + id, { method: "DELETE", headers })).status, 200);
  try {
    const preview = await create(path + "/simulate", {
      model: source.model,
      effort: "low",
      apiKeyId,
      requestTags: ["reasoning"],
    });
    assert.equal(preview.decision.rule.id, rule.id);
    const outbound = await send();
    assert.equal("rules/" + outbound.model, preview.decision.targetModel);
    assert.equal(outbound.reasoning_effort, preview.decision.targetEffort);
    assert.equal(outbound.thinking.budget_tokens, 3000);
    assert.equal((await send({ ...source, metadata: {} })).model, "model");
    await patch({ targetModel: "rules/blocked" });
    await send(source, 403);
    await patch({ targetModel: "openai/gpt-4o" });
    assert.match(await send(source, 400), /not supported by the configured target/);
    await patch({ enabled: false });
    assert.equal((await send()).model, "model");
    const { rule: conn } = await create(path, {
      scope: "connection",
      connectionId,
      name: "Disable thinking",
      effortMode: "force",
      targetEffort: "none",
    });
    try {
      const off = await send({ ...source, thinking: { type: "enabled", budget_tokens: 2100 } });
      assert.equal(off.reasoning_effort, "none");
      assert.equal(off.thinking, undefined);
    } finally {
      await del(conn.id);
    }
  } finally {
    await del(rule.id);
  }
  assert.equal((await send()).reasoning_effort, "low");
  console.log(
    "Reasoning dispatch, simulation, target permissions, connection override and reset passed"
  );
}
