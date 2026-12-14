import { paired } from "./rust-evidence.mjs";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";

export async function checkDecisionPreview({ api, base, dbs, jwt, cookie }) {
  const { POST } = await import("../../src/app/api/combos/decision-preview/route.ts");
  const { clearFeatureFlagOverrideCache } = await import("../../src/lib/db/featureFlags.ts");
  const route = "combos/decision-preview";
  const flag = "COMBO_DECISION_ROUTER_ENABLED";
  const enabled = (value) => {
    for (const db of dbs)
      db.prepare(
        "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('feature_flags',?,?)"
      ).run(flag, String(value));
    clearFeatureFlagOverrideCache(flag);
  };
  const calls = [];
  const server = createServer(async (req, res) => {
    let text = "";
    for await (const part of req) text += part;
    const data = JSON.parse(text);
    calls.push({ path: req.url, decision: req.headers["x-omniroute-decision-model"], body: data });
    res.setHeader("content-type", "application/json");
    const answer = {
      type: "choice",
      choice: "zeta",
      confidence: 0.8,
      probabilities: { zeta: 0.8, alpha: 0.2 },
    };
    switch (data.model) {
      case "refuse":
        answer.type = "refusal";
        break;
      case "other":
        answer.choice = "other";
        break;
      case "clamp":
        answer.confidence = 2;
        answer.probabilities = { zeta: "invalid" };
        break;
      case "bad":
        res.end("not json");
        return;
      case "large":
        res.end(JSON.stringify("x".repeat(65536)));
        return;
      case "error":
        res.writeHead(429);
        res.end("private upstream detail");
        return;
      case "redirect":
        res.writeHead(302, { location: "/unexpected" });
        res.end();
        return;
      case "slow":
        setTimeout(() => res.end("{}"), 1500);
        return;
    }
    const payload = { answers: { route: answer } };
    const model = data.model === "unsafe" ? "not a model name!" : "safe/model-1";
    if (data.messages) {
      const content =
        data.model === "array"
          ? ["```json", { text: JSON.stringify(payload) }, "```"]
          : "answer " + JSON.stringify(payload) + " done";
      res.end(JSON.stringify({ model, choices: [{ message: { content } }] }));
    } else res.end(JSON.stringify({ model, ...payload }));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const origin = "http://127.0.0.1:" + server.address().port;
  const models = ["lab/zeta", "lab/alpha"];
  const decision = { decider: "http", model: "choose", baseUrl: origin };
  const sample = { models, decision, prompt: "  fixture input  " };
  let count = 0;
  const compare = async (body, status = 200) => {
    const label = "decision preview #" + ++count;
    const options = (auth) => ({
      method: "POST",
      headers: { cookie: auth, "content-type": "application/json" },
      body: typeof body === "string" ? body : JSON.stringify(body),
    });
    const before = calls.length;
    const responses = [
      await POST(new Request(base + "/api/" + route, options("auth_token=" + jwt))),
      await api(route, options(cookie)),
    ];
    const values = [];
    for (const response of responses) {
      const v = await response.json();
      assert.equal(response.status, status, label + " " + JSON.stringify(v).slice(0, 240));
      if (v.test?.status === "selected") {
        assert.ok(Number.isInteger(v.test.latencyMs) && v.test.latencyMs >= 0);
        delete v.test.latencyMs;
      }
      assert(!JSON.stringify(v).includes("private upstream detail"));
      values.push(v);
    }
    assert.deepEqual(values[1], values[0], label);
    if (calls.length !== before) {
      assert.equal(calls.length, before + 2, label);
      assert.deepEqual(calls[before + 1], calls[before], label + " provider request");
      assert.equal(calls[before].decision, "1");
    }
    paired("POST", "/api/" + route, status);
    return values[1];
  };
  try {
    enabled(false);
    assert.equal((await api(route, { method: "POST", body: "{}" })).status, 401);
    for (const bad of [
      "{",
      {},
      null,
      [],
      { models: "m" },
      { models: [1, " "] },
      { models: Array(201).fill("x") },
      { models, prompt: " " },
      { models, prompt: "😀".repeat(8001) },
      { models, foo: "extra" },
    ])
      await compare(bad, 400);
    for (const invalid of [
      {},
      { decider: "other" },
      { ...decision, wire: "x" },
      { ...decision, timeoutMs: 2 },
      { ...decision, timeoutMs: 111.5 },
      { ...decision, timeoutMs: "x" },
      { ...decision, minConfidence: 3 },
      { ...decision, baseUrl: "file:///path" },
      { ...decision, baseUrl: "https://user@example.com" },
      { ...decision, baseUrl: "https://example.com?q=yes" },
      { ...decision, extra: 0 },
      { ...decision, descriptions: { " ": "bad" } },
      { ...decision, descriptions: { a: " " } },
      {
        ...decision,
        descriptions: Object.fromEntries(Array.from({ length: 51 }, (_, i) => [i, "d"])),
      },
    ])
      await compare({ models, decision: invalid }, 400);
    for (const db of dbs)
      db.prepare(
        "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('pricing','lab',?)"
      ).run(
        JSON.stringify({
          zeta: { input: 3, output: 4 },
          alpha: { input: 1, output: 1 },
          beta: { input: 0.001238, output: 0.000125 },
        })
      );
    for (const group of [
      [],
      models,
      ["a", "a", "b"],
      [" openai/gpt-4o-mini ", "openai/gpt-4o", "x/custom"],
      ["claude/claude-sonnet-4-5", "openai/gpt-4o", "gemini/gemini-2.5-pro"],
      ["lab/alpha", "lab/zeta[1m]", "lab/beta", "lab/unknown", "lab/repo/zeta"],
      [...models, "other/alpha", "lab/zeta", "missing"],
      Array.from({ length: 63 }, (_, i) => "lab/m" + i),
    ]) {
      const v = await compare({ models: group });
      assert(v.menu.length <= 50);
    }
    await compare({ models, prompt: "😀".repeat(4001) });
    assert.equal((await compare(sample)).test.reason, "disabled");
    enabled(true);
    await compare({ models, decision });
    for (const [patch, reason] of [
      [{ decision: undefined }, "not_configured"],
      [{ decision: { decider: "combo-model" } }, "live_request_only"],
      [{ models: ["one"] }, "single_option"],
      [{ decision: { decider: "http" } }, "not_configured"],
      [{ decision: { decider: "systemone", connectionId: "absent" } }, "missing_credential"],
      [{ decision: { ...decision, baseUrl: "http://localhost:20128" } }, "recursion"],
      [{ decision: { ...decision, connectionId: "missing" } }, "missing_credential"],
    ]) {
      assert.equal((await compare({ ...sample, ...patch })).test.reason, reason);
    }
    assert.equal(calls.length, 0);
    for (const [model, reason] of [
      ["choose"],
      ["array"],
      ["other", "out_of_menu"],
      ["refuse", "refused"],
      ["clamp"],
      ["unsafe"],
      ["bad", "invalid_response"],
      ["large", "invalid_response"],
      ["error", "http_error"],
      ["slow", "timeout"],
      ["redirect", "network_error"],
    ]) {
      const chat = model === "array" || model === "unsafe";
      const config = {
        ...decision,
        model,
        wire: chat ? "openai-chat" : "systemone",
        baseUrl: origin + "/" + model + (chat ? "/v1/" : ""),
        timeoutMs: model === "slow" ? "600" : "1900",
        descriptions: { "lab/zeta": "  custom  ", alpha: "alpha description" },
      };
      const v = await compare({ ...sample, decision: config });
      assert.equal(v.test.reason, reason, model + " " + JSON.stringify(v.test));
      if (!reason) assert.equal(v.test.choice, "zeta");
      if (["error", "slow", "redirect"].includes(model))
        assert.equal((await compare({ ...sample, decision: config })).test.reason, "cooldown");
    }
    await compare({ ...sample, prompt: "😀".repeat(4100) });
    assert.equal(calls.at(-1).body.state.length, 8000);
    assert(!calls.some((c) => c.path === "/unexpected"));
    console.log(
      count + " paired decision previews passed, including both wire formats and cooldown"
    );
  } finally {
    for (const db of dbs) {
      db.prepare("DELETE FROM key_value WHERE namespace='feature_flags' AND key=?").run(flag);
      db.exec("DELETE FROM key_value WHERE namespace='pricing' AND key='lab'");
    }
    clearFeatureFlagOverrideCache(flag);
    server.closeAllConnections();
    server.close();
  }
}
