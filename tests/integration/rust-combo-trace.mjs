import { comparedResponses } from "./rust-evidence.mjs";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";

export async function checkComboTrace({ base, api, cookie, jwt }) {
  const route = await import("../../src/app/api/usage/combo-trace/[id]/route.ts");
  const trace = await import("../../open-sse/services/combo/decisionTrace.ts");
  const { resolveComboTargets } = await import("../../open-sse/services/combo/comboStructure.ts");
  const path = "usage/combo-trace/";
  const headers = { cookie, "content-type": "application/json" };
  const post = async (key, body) => {
    const r = await api(key, { method: "POST", headers, body: JSON.stringify(body) });
    const data = await r.json();
    assert.ok(r.ok, key + " " + JSON.stringify(data.error));
    return data;
  };
  const read = async (id, status = 200) => {
    const ref = await route.GET(
      new Request(base + "/api/" + path + id, { headers: { cookie: "auth_token=" + jwt } }),
      { params: Promise.resolve({ id }) }
    );
    const got = await api(path + id, { headers });
    const clean = (v) =>
      JSON.parse(
        JSON.stringify(v, (key, value) => {
          if (key === "createdAt" || key === "ts") {
            assert(Number.isSafeInteger(value) && Math.abs(Date.now() - value) < 60000);
            return "<time>";
          }
          return value;
        })
      );
    assert.equal(ref.status, status);
    assert.equal(got.status, status);
    comparedResponses(ref, got);
    const actual = await got.json();
    assert.deepEqual(clean(actual), clean(await ref.json()));
    return actual;
  };
  assert.equal((await api(path + "combo-unknown")).status, 401);
  await read("bad", 400);
  await read("combo-unknown", 404);
  const hits = [];
  const mock = createServer(async (req, res) => {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    const { model, stream } = JSON.parse(raw);
    hits.push(model);
    if (model === "busy" || model === "missing") {
      res.writeHead(model === "missing" ? 404 : 503, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: { code: "model_not_found", message: "private failure" } }));
      return;
    }
    const result = {
      model,
      choices: [{ message: { role: "assistant", content: "private output" } }],
    };
    if (stream) {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.end("data: " + JSON.stringify(result) + "\n\ndata: [DONE]\n\n");
    } else {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify(result));
    }
  });
  mock.listen(0, "127.0.0.1");
  await once(mock, "listening");
  try {
    const { node } = await post("provider-nodes", {
      name: "Trace fixture",
      prefix: "tracefixture",
      apiType: "chat",
      baseUrl: "http://127.0.0.1:" + mock.address().port + "/v1",
    });
    await post("providers", {
      provider: node.id,
      name: "private account",
      apiKey: "private-credential",
    });
    const combos = [];
    const add = async (name, models) => {
      const combo = await post("combos", { name, models, strategy: "priority" });
      combos.push(combo);
      return combo;
    };
    const call = async (model, stream = false) => {
      const response = await fetch(base + "/v1/chat/completions", {
        method: "POST",
        headers,
        body: JSON.stringify({
          model,
          stream,
          messages: [{ role: "user", content: "private prompt " + Math.random() }],
        }),
      });
      const id = response.headers.get("x-omniroute-combo-trace");
      const body = await response.text();
      if (stream) assert(body.includes("[DONE]"));
      return { status: response.status, id, body };
    };
    const model = (id) => "tracefixture/" + id;
    assert.equal((await call(model("direct"))).id, null);
    const check = async (combo, expected, status = 200, stream = false, skipped = false) => {
      hits.length = 0;
      const r = await call(combo.name, stream);
      assert.equal(r.status, status, r.body.slice(0, 140));
      assert.match(r.id, /^combo-[a-f0-9-]{36}$/);
      assert.deepEqual(hits, expected);
      const targets = resolveComboTargets(combo, combos);
      trace.startComboTrace(r.id, { strategy: combo.strategy, comboName: combo.name });
      for (const [i, target] of targets.entries()) {
        if (i >= expected.length + Number(skipped)) break;
        const skip = i === 0 && skipped;
        trace.recordComboDecision(r.id, {
          step: target.executionKey,
          target: target.modelStr,
          decision: skip ? "skipped_before_dispatch" : "dispatched",
          ...(skip && { reason: "model_lockout" }),
        });
      }
      trace.finalizeComboTrace(r.id, targets);
      trace.finishComboTrace(r.id, { status });
      const actual = await read(r.id);
      assert(!JSON.stringify(actual).includes("private"));
      assert(actual.decisions.every((d) => d.ts >= actual.createdAt));
      return r.id;
    };
    const simple = await add("primary-combo", [model("first"), model("later")]);
    const id = await check(simple, ["first"]);
    assert.notEqual(await check(simple, ["first"], 200, true), id);
    const nested = await add("nested-test", [
      { id: "custom-first", kind: "model", model: model("busy") },
      { id: "nested-ref", kind: "combo-ref", comboName: simple.name },
    ]);
    await check(nested, ["busy", "first"]);
    const locked = await add("lock-test", [model("missing"), model("available")]);
    await check(locked, ["missing", "available"]);
    await check(locked, ["available"], 200, false, true);
    await check(await add("failed-test", [model("busy")]), ["busy"], 503);
    const large = await add(
      "fractional-pool",
      Array.from({ length: 125 }, (_, i) => ({
        kind: "model",
        id: "entry-" + i,
        model: model("candidate-" + i),
        weight: 0.8,
      }))
    );
    await check(large, ["candidate-0"]);
    await read(id);
    // The response stream finishes before its usage write. Wait for the
    // final invocation, then check the list, search and detail contracts.
    async function logs(query = "") {
      const response = await api("usage/call-logs" + query, { headers });
      assert.equal(response.status, 200);
      return response.json();
    }
    const deadline = Date.now() + 5000;
    let all;
    do {
      all = await logs();
      if (all.some((r) => r.comboName === large.name)) break;
      await new Promise((resolve) => setTimeout(resolve, 30));
    } while (Date.now() < deadline);
    const direct = all.find((r) => r.model === "direct");
    assert.equal(direct.comboStepId, null);
    assert.equal(direct.comboExecutionKey, null);
    const largeRow = all.find((r) => r.comboName === large.name);
    assert.equal(largeRow.comboStepId, "entry-0");
    assert.equal(largeRow.comboExecutionKey, "entry-0");
    const [failed, passed] = resolveComboTargets(nested, combos);
    for (const target of [failed, passed]) {
      const rows = await logs("?search=" + encodeURIComponent(target.executionKey));
      assert.equal(rows.length, 1);
      const row = rows[0];
      assert.equal(row.comboName, nested.name);
      assert.equal(row.comboStepId, target.stepId);
      assert.equal(row.comboExecutionKey, target.executionKey);
      assert.equal(row.status, target === failed ? 503 : 200);
      const response = await api("usage/call-logs/" + row.id, { headers });
      assert.equal(response.status, 200);
      const detail = await response.json();
      assert.equal(detail.comboStepId, row.comboStepId);
      assert.equal(detail.comboExecutionKey, row.comboExecutionKey);
    }
    assert.equal(all.filter((r) => r.comboName === locked.name && r.model === "missing").length, 1);
    console.log("Combo step ids and nested execution keys in call logs, search and details passed");
    console.log(
      "Combo trace auth, direct bypass, 7 recorded invocations, SSE, fallback, model lockout and terminal failure passed"
    );
  } finally {
    mock.closeAllConnections();
    mock.close();
  }
}
