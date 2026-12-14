import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";

export async function checkPayload({ base, api, cookie }) {
  const handlers = await import("../../src/app/api/settings/payload-rules/route.ts");
  const { applyPayloadRules } = await import("../../open-sse/services/payloadRules.ts");
  const path = "settings/payload-rules";
  const headers = { cookie, "content-type": "application/json" };
  let count = 0;
  async function both(body, status = 200) {
    const method = body === undefined ? "GET" : "PUT";
    const options = {
      method,
      headers,
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const expected = await handlers[method](new Request(base + "/api/" + path, options));
    const actual = await api(path, options);
    const want = await expected.json();
    const got = await actual.json();
    assert.equal(expected.status, status, JSON.stringify(want));
    assert.equal(actual.status, status, JSON.stringify(got));
    comparedResponses(expected, actual);
    assert.deepEqual(got, want);
    count++;
    return got;
  }
  assert.equal((await api(path)).status, 401);
  await both();
  const models = [{ name: "  Mo?e* ", protocol: " OPENAI " }];
  const params = { temperature: 0.3 };
  for (const input of [
    "{",
    null,
    {},
    { foo: true },
    { default: [{}] },
    { override: [{ models: [], params: {} }] },
    { filter: [{ models, params: ["constructor.x"] }] },
    { default: [{ models, params: { "a.prototype": 1 } }] },
    { override: [{ models, params, unknown: true }] },
    ...[
      { path: "a", op: "eq" },
      { path: "a", op: "in", value: 42 },
      { path: "a", op: "missing", value: null },
      { path: ".", op: "exists" },
      { path: "x", op: "invalid" },
    ].map((c) => ({ override: [{ models, params, when: [c] }] })),
  ])
    await both(input, 400);
  const rules = await both({
    default: [
      { models, params: { temperature: 1, "metadata.enabled": true, "metadata.mode": "default" } },
    ],
    defaultRaw: [{ models, params: { "metadata.list": "[1,2,3]", "metadata.n": "null" } }],
    "default-raw": [{ models, params: { "metadata.str": "plain-text" } }],
    override: [
      { models: [{ name: "*", protocol: "claude" }], params: { temperature: 4 } },
      {
        models,
        params: {
          " metadata.nested.1.x ": 7,
          temperature: 0.25,
          "generationConfig.thinkingConfig.thinkingLevel": "HIGH",
        },
        when: [
          { op: "eq", path: "metadata.list", value: [1, 2, 3] },
          { op: "exists", path: "metadata.n" },
          { op: "in", path: "metadata.mode", value: ["direct", "local"] },
          { op: "neq", path: "missing", value: true },
          { op: "missing", path: "metadata.absent" },
        ],
      },
    ],
    filter: [
      {
        models,
        params: ["metadata.list.1", "metadata.enabled", "missing.x"],
        when: [{ op: "eq", path: "temperature", value: 0.25 }],
      },
    ],
  });
  assert.deepEqual(await both(), rules);
  const received = [];
  const streams = [];
  const mock = createServer(async (req, res) => {
    let raw = "";
    for await (const chunk of req) raw += chunk;
    const body = JSON.parse(raw);
    received.push(body);
    const message = body.messages[0].content;
    if (message === "run-receipt") {
      res.writeHead(200, { "content-type": "text/event-stream" });
      const chunks = [
        {
          choices: [],
          usage: {
            prompt_tokens: 23,
            cache_read_input_tokens: 8,
            cache_creation: { ephemeral_5m_input_tokens: 12 },
          },
        },
        {
          choices: [],
          usage: { completion_tokens: 4, cache_creation: { ephemeral_1h_input_tokens: 2 } },
        },
      ];
      for (const event of chunks) res.write("data: " + JSON.stringify(event) + "\n\n");
      res.end("data: [DONE]\n\n");
      return;
    }
    if (message === "hold-concurrency-stream") {
      streams.push(res);
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write('data: {"choices":[{"delta":{"content":"open"}}]}\n\n');
      return;
    }
    if (
      [
        "File file-1 not found",
        "No endpoints found that support the requested tools",
        "Model not found",
        "Model model is not supported",
      ].includes(message)
    ) {
      res.writeHead(message.endsWith("supported") ? 400 : 404, {
        "content-type": "application/json",
      });
      res.end(JSON.stringify({ error: { message } }));
      return;
    }
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        model: "model",
        usage: { prompt_tokens: 4, completion_tokens: 3, total_tokens: 7 },
        choices: [{ message: { role: "assistant", content: "ok" } }],
      })
    );
  });
  mock.listen(0, "127.0.0.1");
  await once(mock, "listening");
  try {
    async function create(path, data) {
      const r = await api(path, { method: "POST", headers, body: JSON.stringify(data) });
      const v = await r.json();
      assert(r.ok, path + " " + JSON.stringify(v).slice(0, 120));
      return v;
    }
    const { node } = await create("provider-nodes", {
      name: "Payload",
      prefix: "rules",
      apiType: "chat",
      baseUrl: "http://127.0.0.1:" + mock.address().port + "/v1",
    });
    const { connection } = await create("providers", {
      provider: node.id,
      name: "Payload",
      apiKey: "local-fixture",
    });
    const { key } = await create("keys", {
      name: "Payload",
      allowedModels: ["rules/model", "rules/other"],
    });
    const chat = (body) =>
      fetch(base + "/v1/chat/completions", {
        method: "POST",
        headers: { "content-type": "application/json", authorization: "Bearer " + key },
        body: JSON.stringify(body),
      });
    for (const [model, mode] of [
      ["model", "direct"],
      ["model", "other"],
      ["other", "local"],
    ]) {
      const input = {
        model,
        messages: [{ role: "user", content: mode }],
        temperature: 0.7,
        metadata: { mode },
        generationConfig: { thinkingConfig: { thinkingBudget: 30 } },
      };
      const response = await chat({ ...input, model: "rules/" + model });
      assert.equal(response.status, 200, await response.text());
      const expected = applyPayloadRules(input, model, "openai", rules).payload;
      const actual = received.shift();
      // The provider receives serialized JSON. Array holes become null on the wire.
      assert.deepEqual(actual, JSON.parse(JSON.stringify(expected)));
    }
    await both({ override: [{ models, params: { model: "restricted" } }] });
    assert.equal(
      (await chat({ model: "rules/model", messages: [{ role: "user", content: "forbidden" }] }))
        .status,
      403
    );
    assert.equal(received.length, 0);
    await both({ filter: [] });
    await both();
    const checkRun = async (value, runId) => {
      const response = await fetch(base + "/v1/chat/completions", {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: "Bearer " + value,
          "x-omniroute-session-id": runId,
        },
        body: JSON.stringify({
          model: "rules/model",
          stream: true,
          messages: [{ role: "user", content: "run-receipt" }],
        }),
      });
      const raw = await response.text();
      assert.equal(response.status, 200, raw);
      assert(raw.includes("[DONE]"));
      received.shift();
      const costs = await api("usage/by-run?run_id=" + encodeURIComponent(runId), { headers });
      assert.equal(costs.status, 200);
      return (await costs.json()).rows;
    };
    const price = await api("pricing", {
      method: "PATCH",
      headers,
      body: JSON.stringify({ rules: { model: { input: 1, output: 2 } } }),
    });
    assert.equal(price.status, 200);
    const measured = await create("keys", {
      name: "Quota receipt",
      allowedModels: ["rules/model"],
    });
    const quotaPath = "usage/key-quota";
    const limits = (body) => create(quotaPath, { apiKeyId: measured.id, ...body });
    await limits({ rpmLimit: 0.1, tpmLimit: 1, monthlyAmountUsd: 0.00002 });
    const ledger = await checkRun(measured.key, "fixture/run-1");
    assert.equal(ledger.length, 1);
    assert.equal(ledger[0].tokensInput, 23);
    assert.equal(ledger[0].tokensOutput, 4);
    assert.equal(ledger[0].tokensCacheRead, 8);
    assert.equal(ledger[0].tokensCacheCreation, 14);
    assert.equal(ledger[0].amountUsd, 0.000031);
    const blocked = async (reason) => {
      const before = received.length;
      const response = await fetch(base + "/v1/chat/completions", {
        method: "POST",
        headers: { "content-type": "application/json", authorization: "Bearer " + measured.key },
        body: JSON.stringify({
          model: "rules/model",
          messages: [{ role: "user", content: "must not dispatch" }],
        }),
      });
      assert.equal(response.status, 429);
      const error = await response.json();
      assert.equal(error.error.message, reason);
      assert.equal(received.length, before);
    };
    await blocked("Token-per-minute quota exceeded for this API key");
    await limits({ tpmLimit: null });
    await blocked("Request-per-minute quota exceeded for this API key");
    await limits({ rpmLimit: 0 });
    await blocked("Monthly USD quota exceeded for this API key");
    await limits({ monthlyAmountUsd: 1 });
    const privacy = await create("keys", {
      name: "Private Run",
      noLog: true,
      allowedModels: ["rules/model"],
    });
    assert.deepEqual(await checkRun(privacy.key, "fixture/run-private"), []);
    const cache = await (await api("usage/cache-health?model=rules%2Fmodel", { headers })).json();
    assert.equal(cache.cacheWrite5mTotal, 12);
    assert.equal(cache.cacheWrite1hTotal, 2);
    assert.equal(
      (await api("pricing?provider=rules&model=model", { method: "DELETE", headers })).status,
      200
    );
    assert.deepEqual(await checkRun(measured.key, "fixture/unpriced"), []);
    await blocked(
      "Monthly USD quota cannot be enforced: a model without a price was used this month"
    );
    assert.equal(
      (await api(quotaPath + "?apiKeyId=" + measured.id, { method: "DELETE", headers })).status,
      200
    );
    console.log(
      "Live SSE session costs, split cache counters, private runs and key quota enforcement passed"
    );
    const tokenPath = "usage/token-limits";
    const setCap = async (owner, fields) =>
      (await create(tokenPath, { apiKeyId: owner.id, scopeType: "global", ...fields })).limit;
    const getCaps = async (owner) =>
      (await (await api(tokenPath + "?apiKeyId=" + owner.id, { headers })).json()).limits;
    const deleteCap = async (cap) => {
      assert.equal(
        (await api(tokenPath + "?id=" + cap.id, { method: "DELETE", headers })).status,
        200
      );
    };
    const rejectCap = async (owner, expected, resolved = false) => {
      const before = received.length;
      const response = await fetch(base + "/v1/chat/completions", {
        method: "POST",
        headers: { "content-type": "application/json", authorization: "Bearer " + owner.key },
        body: JSON.stringify({
          model: "rules/model",
          messages: [{ role: "user", content: "token limit must prevent dispatch" }],
        }),
      });
      const { error } = await response.json();
      assert.equal(response.status, 429, JSON.stringify(error));
      assert.equal(error.code, resolved ? "TOKEN_LIMIT_EXCEEDED" : "token_limit_exceeded");
      assert(error.message.includes(expected), error.message);
      if (!resolved) {
        assert.equal(response.headers.get("retry-after"), String(error.retry_after));
        assert(Date.parse(error.reset_at) > Date.now());
      }
      assert.equal(received.length, before);
    };
    // Two completed streams existed before the first limit was created.
    const total = await setCap(measured, { tokenLimit: 81 });
    assert.equal((await getCaps(measured))[0].tokensUsed, 54);
    await checkRun(measured.key, "fixture/seed");
    assert.equal((await getCaps(measured))[0].tokensUsed, 81);
    await rejectCap(measured, "account: 81/81 tokens");
    await deleteCap(total);
    const modelCap = await setCap(measured, {
      scopeType: "model",
      scopeValue: "model",
      metric: "output",
      tokenLimit: 12,
    });
    await rejectCap(measured, 'model "model": 12/12 tokens', true);
    await deleteCap(modelCap);
    const providerCap = await setCap(measured, {
      scopeType: "provider",
      scopeValue: node.id,
      metric: "input",
      tokenLimit: 69,
    });
    await rejectCap(measured, "69/69 tokens", true);
    await deleteCap(providerCap);
    const hidden = await setCap(privacy, { metric: "input", tokenLimit: 23 });
    assert.deepEqual(await checkRun(privacy.key, "fixture/private-budget"), []);
    assert.equal((await getCaps(privacy))[0].tokensUsed, 23);
    await rejectCap(privacy, "account: 23/23 input tokens");
    await deleteCap(hidden);
    console.log("Live token limits, history seeding, resolved scopes and private counters passed");
    const { createDefaultKeyTemplatePolicy } =
      await import("../../src/shared/types/keyTemplates.ts");
    const issuePolicy = (key) => {
      const policy = createDefaultKeyTemplatePolicy();
      Object.assign(policy.key, key);
      return create("keys", { name: "Template dispatch", policy });
    };
    const dispatch = async (issued, model, status, path = "/v1/chat/completions") => {
      const before = received.length;
      const res = await fetch(base + path, {
        method: "POST",
        headers: { "content-type": "application/json", authorization: "Bearer " + issued.key },
        body: JSON.stringify({ model, messages: [{ role: "user", content: "policy test" }] }),
      });
      assert.equal(res.status, status, model + " via " + path);
      await res.text();
      assert.equal(received.length - before, status === 200 ? 1 : 0);
    };
    await create("combos", { name: "template-combo", models: ["rules/model"] });
    const locked = await issuePolicy({
      modelAccessMode: "restricted",
      allowedCombos: [],
      blockedModels: ["rules/oth*"],
      ipAllowlist: ["127.0.0.0/8"],
      allowedEndpoints: ["chat"],
    });
    await dispatch(locked, "rules/model", 403);
    await dispatch(locked, "template-combo", 403);
    assert.equal(
      (await fetch(base + "/v1/models", { headers: { authorization: "Bearer " + locked.key } }))
        .status,
      403
    );
    await create("keys/" + locked.id + "/access", {
      add: { models: ["rules/model", "rules/other"] },
    });
    await dispatch(locked, "rules/model", 200);
    await dispatch(locked, "rules/other", 403);
    await create("keys/" + locked.id + "/access", {
      remove: { models: ["rules/model", "rules/other"] },
      add: { combos: ["combo/template-combo"] },
    });
    await dispatch(locked, "rules/model", 403);
    await dispatch(locked, "template-combo", 200);
    const blockedTarget = await issuePolicy({ blockedModels: ["rules/*"] });
    await dispatch(blockedTarget, "template-combo", 403);
    await dispatch(await issuePolicy({ isBanned: true }), "rules/model", 403);
    await dispatch(await issuePolicy({ ipAllowlist: ["192.0.2.1"] }), "rules/model", 403);
    await dispatch(
      await issuePolicy({ allowedEndpoints: ["embeddings"] }),
      "rules/model",
      403,
      "/api/v1/chat/completions"
    );
    console.log("Template model, combo, endpoint, ban and IP restrictions passed against loopback");
    const { checkModelLocks } = await import("./model-locks.mjs");
    await checkModelLocks({
      base,
      api,
      headers,
      chat,
      provider: node.id,
      connectionId: connection.id,
      received,
    });
    const { checkQuotaAdmission } = await import("./quota.mjs");
    await checkQuotaAdmission({
      api,
      base,
      headers,
      create,
      received,
      connectionId: connection.id,
    });
    const { checkReasoningDispatch } = await import("./reasoning.mjs");
    await checkReasoningDispatch({
      headers,
      api,
      base,
      create,
      received,
      connectionId: connection.id,
    });
    const { checkGamificationDispatch } = await import("./gamification.mjs");
    await checkGamificationDispatch({ api, base, headers, create, received, provider: node.id });
    const { teamAdmission } = await import("./teams.mjs");
    await teamAdmission({ api, base, headers, create, received });
    const { checkBudgetAdmission } = await import("./budgets.mjs");
    await checkBudgetAdmission({ api, base, headers, create, received });
    const { checkMeasuredContext } = await import("./compression-analytics.mjs");
    await checkMeasuredContext({ api, base, headers, create, received });
    const { checkQueue } = await import("./concurrency.mjs");
    await checkQueue({
      api,
      base,
      headers,
      create,
      received,
      streams,
      connection: connection.id,
      provider: node.id,
    });
  } finally {
    mock.closeAllConnections();
    mock.close();
  }
  console.log(
    count + " payload settings responses, 3 outbound bodies and model restrictions passed"
  );
}
