// Operations on disposable installations only. Only labels, numeric status
// codes and named assertions are exported. Never store response bodies or IDs.
import assert from "node:assert/strict";
import { isDeepStrictEqual } from "node:util";
import { readFileSync } from "node:fs";

import { inference } from "./paired-inference.mjs";
import { protocols } from "./paired-protocols.mjs";
import { storageChecks } from "./paired-storage.mjs";
import { cliChecks } from "./paired-cli.mjs";
export async function paired({
  uploadOK,
  native,
  home,
  base,
  cookie,
  node,
  connection,
  setup,
  upstream,
}) {
  const observations = {};
  const checks = [...setup],
    problems = [];
  const path = (p) => (p.startsWith("/") ? p : "/api/" + p);
  const test = (ok, message) => {
    if (!ok) problems.push(message);
  };
  async function api(method, resource, body, expected = {}, status = 0, template) {
    const action = method + " " + (template || path(resource).split("?")[0]);
    const res = await fetch(base + path(resource), {
      method,
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify(body),
      redirect: "manual",
      signal: AbortSignal.timeout(8000),
    });
    if (resource === "auth/logout") {
      test(/auth_token=;/i.test(res.headers.get("set-cookie") ?? ""), "Logout must expire cookie");
      cookie = "";
    }
    if (resource.startsWith("rate-limit?")) {
      const url = new URL(res.headers.get("location"), base);
      test(
        url.pathname + url.search === "/api/rate-limits?provider=bench",
        action + " redirect query"
      );
    }
    const text = await res.text();
    let json;
    try {
      if (resource === "init") json = { text };
      else if (resource.endsWith(":streamGenerateContent")) {
        const data = text
          .split(/\r?\n/)
          .filter((line) => line.startsWith("data:"))
          .map((line) => line.slice(5).trim());
        json = {
          done: data.pop() === "[DONE]",
          content: data.map((row) => JSON.parse(row).choices?.[0]?.delta?.content ?? "").join(""),
        };
      } else if (resource === "v1/api/chat" && body.stream) {
        const chunks = text
          .trim()
          .split("\n")
          .map((row) => JSON.parse(row));
        json = {
          done: chunks.at(-1).done,
          message: { content: chunks.map((chunk) => chunk.message.content).join("") },
        };
      } else json = JSON.parse(text);
    } catch {
      test(!res.ok, action + " expected JSON");
      json = {};
    }
    const rust = res.headers.get("x-omniroute-backend") === "rust";
    const expectedStatus =
      status === 400 &&
      resource === "settings/memory" &&
      !rust &&
      process.argv.includes("--original")
        ? 500
        : status;
    test(expectedStatus ? res.status === expectedStatus : res.ok, action + " status " + res.status);
    if (resource === "settings/memory" && status === 400 && expectedStatus === 400) {
      const field = Object.keys(body)[0];
      const messages = {
        maxTokens: "Too big: expected number to be <=16000",
        retentionDays: "Too small: expected number to be >=1",
        strategy: 'Invalid option: expected one of "recent"|"semantic"|"hybrid"',
      };
      expected = {
        error: { message: "Invalid request", details: [{ field, message: messages[field] }] },
      };
    }
    const fields = Object.keys(expected);
    for (const [field, value] of Object.entries(expected)) {
      const actual = field.split(".").reduce((v, k) => v?.[k], json);
      test(isDeepStrictEqual(actual, value), action + " field " + field);
    }
    checks.push({ action, status: res.status, fields });
    return json;
  }
  const get = (p, fields, template) => api("GET", p, undefined, fields, 0, template);
  const del = (p, template) => api("DELETE", p, undefined, {}, 0, template);
  const put = (p, body, fields, template) => api("PUT", p, body, fields, 0, template);
  const post = (p, body, fields, template) => api("POST", p, body, fields, 0, template);
  const invalid = (p, body, method = "PUT") => api(method, p, body, {}, 400);
  const group = async (label, run) => {
    try {
      await run();
    } catch (e) {
      problems.push(label + " " + e.name);
    }
  };
  await group("settings", async () => {
    for (const [name, body] of Object.entries({
      "system-prompt": { enabled: true, prompt: "local test" },
      "thinking-budget": { mode: "custom", customBudget: 512, effortLevel: "low" },
      "codex-service-tier": { enabled: true },
      memory: { enabled: true, maxTokens: 321, retentionDays: 7, strategy: "recent" },
      "auto-disable-accounts": { enabled: true, threshold: 4 },
    })) {
      const p = "settings/" + name;
      await put(p, body, body);
      await get(p, body);
    }
    await put("settings/system-prompt", { enabled: false }, { enabled: false });
    await put("settings/thinking-budget", { mode: "passthrough" }, { mode: "passthrough" });
    const aliases = "settings/model-aliases";
    await put(
      aliases,
      { aliases: { legacy: "bench/synthetic" } },
      { "custom.legacy": "bench/synthetic" }
    );
    await post(aliases, { from: "old", to: "bench/other" }, { "custom.old": "bench/other" });
    await api("DELETE", aliases, { from: "old" }, { custom: { legacy: "bench/synthetic" } });
    await get(aliases, { custom: { legacy: "bench/synthetic" } });
    await api("PATCH", "settings/combo-defaults", {
      comboDefaults: { strategy: "round-robin", maxRetries: 2 },
    });
    await get("settings/combo-defaults", {
      "comboDefaults.strategy": "round-robin",
      "comboDefaults.maxRetries": 2,
    });
    await put("settings/ip-filter", {
      enabled: false,
      mode: "blacklist",
      blacklist: ["192.0.2.10"],
    });
    await get("settings/ip-filter", { enabled: false, blacklist: ["192.0.2.10"] });
    await post("settings/require-login", { requireLogin: true }, { success: true });
    await get("settings/require-login", { requireLogin: true });
    for (const name of ["task-routing", "background-degradation"]) {
      const p = "settings/" + name;
      await put(p, { enabled: true }, { enabled: true });
      await get(p, { enabled: true });
      await post(p, { action: "reset-stats" }, { "stats.detected": 0 });
      await put(p, { enabled: false }, { enabled: false });
    }
    for (const [name, body] of [
      ["memory", { maxTokens: 16001 }],
      ["memory", { strategy: "invalid" }],
      ["memory", { retentionDays: 0 }],
      ["auto-disable-accounts", { enabled: true, threshold: 11 }],
      ["auto-disable-accounts", { threshold: 2 }],
      ["thinking-budget", { mode: "invalid" }],
      ["thinking-budget", { customBudget: -1 }],
      ["thinking-budget", { effortLevel: "bad" }],
      ["system-prompt", {}],
      ["system-prompt", { unknown: true }],
      ["codex-service-tier", {}],
      ["model-aliases", { aliases: { x: " " } }],
    ])
      await invalid("settings/" + name, body);
    await get("settings/memory", { maxTokens: 321, retentionDays: 7, strategy: "recent" });
    await get("settings/auto-disable-accounts", { threshold: 4 });
    await get("settings/thinking-budget", {
      mode: "passthrough",
      customBudget: 10240,
      effortLevel: "medium",
    });
    await put("settings/thinking-budget", { customBudget: "768" }, { customBudget: 768 });
    await post("logs/detail", { enabled: true }, { enabled: true });
    await post("logs/detail", { enabled: false }, { enabled: false });
  });
  await group("models", async () => {
    const combo = await post("combos", { name: "paired", models: ["bench/synthetic"] });
    if (!combo.id) return;
    await post(
      "combos/test",
      { comboName: "paired" },
      { comboName: "paired", "results.0.status": "ok" }
    );
    await get(
      "combos/" + combo.id,
      { name: "paired", models: ["bench/synthetic"] },
      "/api/combos/[id]"
    );
    const { mapping } = await post("model-combo-mappings", {
      pattern: "pair-*",
      comboId: combo.id,
    });
    const mp = "model-combo-mappings/" + mapping.id,
      mt = "/api/model-combo-mappings/[id]";
    await get(mp, { "mapping.pattern": "pair-*" }, mt);
    await put(mp, { pattern: "changed-*" }, { "mapping.pattern": "changed-*" }, mt);
    await get(mp, { "mapping.pattern": "changed-*" }, mt);
    await del(mp, mt);
    await del("combos/" + combo.id, "/api/combos/[id]");
    await post(
      "fallback/chains",
      { model: "paired", chain: [{ provider: "bench", priority: 1, enabled: true }] },
      { success: true }
    );
    await get("fallback/chains", { "paired.0.provider": "bench" });
    await api("DELETE", "fallback/chains", { model: "paired" }, { removed: true });
    await put("models", { model: "legacy", alias: "bench/synthetic" }, { success: true });
    await get("models/alias", { "aliases.legacy": "bench/synthetic" });
    await del("models/alias?alias=legacy");
    await api("PATCH", "pricing", { bench: { synthetic: { input: 1, output: 2 } } });
    await get("pricing", { "bench.synthetic.input": 1, "bench.synthetic.output": 2 });
    await del("pricing?provider=bench&model=synthetic");
    await post("rate-limits", { connectionId: connection.id, enabled: false }, { enabled: false });
    await post("rate-limits", { connectionId: connection.id, enabled: true }, { enabled: true });
    await post(
      "translator/detect",
      { body: { messages: [{ role: "user", content: "hi" }] } },
      { format: "openai" }
    );
    await post(
      "translator/translate",
      {
        body: { model: "bench/synthetic", messages: [{ role: "user", content: "hi" }] },
        step: "direct",
        targetFormat: "claude",
      },
      { "result.max_tokens": 64000 }
    );
  });
  await group("key", async () => {
    const key = await post("keys", { name: "local verification" }, { name: "local verification" });
    if (!key.id) return;
    const p = "keys/" + key.id,
      t = "/api/keys/[id]";
    const info = await get(p, { name: "local verification" }, t);
    test(info.key !== key.key, "unmasked key");
    await api("GET", p + "/reveal", undefined, {}, 403, t + "/reveal");
    await api("PATCH", p, { name: "changed", noLog: true, allowedModels: ["bench/*"] }, {}, 0, t);
    await get(p, { name: "changed", noLog: true, allowedModels: ["bench/*"] }, t);
    await post(
      "usage/budget",
      { apiKeyId: key.id, dailyLimitUsd: 4, monthlyLimitUsd: 99 },
      { success: true }
    );
    await get("usage/budget?apiKeyId=" + key.id, { dailyTotal: 0 });
    await del(p, t);
    await api("GET", p, undefined, {}, 404, t);
  });
  await group("hook", async () => {
    const { webhook } = await post(
      "webhooks",
      { url: upstream + "/hook", description: "local", events: ["test.ping"] },
      { "webhook.description": "local" }
    );
    const p = "webhooks/" + webhook.id,
      t = "/api/webhooks/[id]";
    await get(p, { "webhook.description": "local" }, t);
    await put(p, { description: "updated" }, { "webhook.description": "updated" }, t);
    await get(p, { "webhook.description": "updated" }, t);
    await post(p + "/test", {}, { delivered: true, status: 200 }, t + "/test");
    await del(p, t);
    await api("GET", p, undefined, {}, 404, t);
  });
  await group("provider", async () => {
    const p = "providers/" + connection.id,
      t = "/api/providers/[id]";
    await get(p, { "connection.name": "Mock" }, t);
    await put(p, { name: "new-name" }, { "connection.name": "new-name" }, t);
    await get(p, { "connection.name": "new-name" }, t);
    await put(p, { name: "Mock" }, { "connection.name": "Mock" }, t);
    await post("provider-models", {
      provider: node.id,
      modelId: "vec",
      supportedEndpoints: ["embeddings"],
    });
    await get("provider-models?provider=" + node.id, { "models.0.id": "vec" });
    const endpoint = "provider-models?provider=" + node.id;
    const prefs = {
      provider: node.id,
      modelId: "vec",
      modelName: "Vector",
      normalizeToolCallId: true,
      compatByProtocol: { openai: { preserveOpenAIDeveloperRole: true } },
    };
    await put("provider-models", prefs, {
      "model.name": "Vector",
      "model.supportedEndpoints": ["embeddings"],
    });
    await api("PUT", "provider-models", { ...prefs, modelId: "absent" }, {}, 404);
    await api(
      "PATCH",
      "provider-models",
      { provider: node.id, modelIds: ["vec"], isHidden: true },
      {},
      400
    );
    await api(
      "PATCH",
      endpoint,
      { modelIds: ["vec", " vec ", "default-id"], isHidden: true },
      { updated: 2, "models.0.isHidden": true, "modelCompatOverrides.0.isHidden": true }
    );
    await get(endpoint, {
      "models.0.name": "Vector",
      "models.0.compatByProtocol.openai.preserveOpenAIDeveloperRole": true,
      "modelCompatOverrides.0.id": "default-id",
    });
    await api(
      "PATCH",
      endpoint + "&model=vec",
      { isHidden: false },
      { updated: 1, "models.0.isHidden": false }
    );
    await invalid("provider-models", { ...prefs, upstreamHeaders: { "Content-Length": "56" } });
    await invalid("provider-models", { ...prefs, supportedEndpoints: ["invalid"] });
    await del("provider-models?provider=" + node.id + "&model=vec");
    const model = { provider: node.id, modelId: "synthetic" };
    await post("provider-models", model);
    for (const value of ["first", "second"]) {
      await put("provider-models", {
        ...model,
        upstreamHeaders: { "x-local-model": "base" },
        compatByProtocol: { openai: { upstreamHeaders: { "x-local-model": value } } },
      });
      await post(
        "v1/chat/completions",
        {
          model: "bench/synthetic",
          stream: false,
          messages: [{ role: "user", content: "model-header-" + value }],
        },
        { "choices.0.message.content": value }
      );
    }
    await put("provider-models", {
      ...model,
      normalizeToolCallId: false,
      preserveOpenAIDeveloperRole: true,
      compatByProtocol: {
        openai: { normalizeToolCallId: true, preserveOpenAIDeveloperRole: false },
      },
    });
    await post(
      "v1/chat/completions",
      {
        model: "bench/synthetic",
        messages: [
          { role: "developer", content: "local" },
          { role: "user", content: "call" },
          {
            role: "assistant",
            content: null,
            tool_calls: [
              {
                id: "call_long_test_id",
                type: "function",
                function: { name: "foo", arguments: "{}" },
              },
            ],
          },
          { role: "tool", tool_call_id: "call_long_test_id", content: "done" },
          { role: "user", content: "model-flags" },
        ],
        stream: false,
      },
      { "choices.0.message.content": "system-matched" }
    );
    await del(endpoint + "&model=synthetic");
    await post(p + "/test", {}, { valid: true }, t + "/test");
    await get(p + "/models", {}, t + "/models");
    await post(p + "/sync-models", {}, {}, t + "/sync-models");
  });
  await group("skills", async () => {
    const skill = await post(
      "skills/install",
      {
        name: "file_read",
        version: "1.0.0",
        description: "local",
        schema: {},
        handlerCode: "file_read",
      },
      { success: true }
    );
    if (!skill.id) return;
    const p = "skills/" + skill.id,
      t = "/api/skills/[id]";
    await put(p, { enabled: false }, { success: true, enabled: false }, t);
    await put(p, { enabled: true }, { success: true, enabled: true }, t);
    await del(p, t);
  });
  for (const p of ["settings/proxies", "v1/management/proxies"])
    await group(p, async () => {
      const item = await post(
        p,
        { type: "http", name: "test-local", host: "127.0.0.1", port: 19567 },
        { name: "test-local" }
      );
      if (!item.id) return;
      await api("PATCH", p, { id: item.id, name: "updated" }, { name: "updated" });
      await get(p, { "items.0.name": "updated" });
      await put(
        p + "/assignments",
        { scope: "account", scopeId: connection.id, proxyId: item.id },
        { success: true }
      );
      await put(
        p + "/bulk-assign",
        { scope: "account", scopeIds: [connection.id], proxyId: null },
        { success: true, requested: 1, updated: 1 }
      );
      await del(p + "?id=" + item.id);
    });
  await group("legacy", async () => {
    await put("settings/proxy", {
      level: "provider",
      id: "test",
      proxy: { type: "http", host: "127.0.0.1", port: 12345 },
    });
    await del("settings/proxy?level=provider&id=test");
  });
  await group("limits", async () => {
    for (const [type, id, param] of [
      ["accounts", connection.id, "[id]"],
      ["providers", node.id, "[provider]"],
    ]) {
      const p = "v1/" + type + "/" + id + "/limits",
        t = "/api/v1/" + type + "/" + param + "/limits";
      await put(p, { maxActiveKeys: 2 }, {}, t);
      await get(p, { "limits.maxActiveKeys": 2 }, t);
    }
    await get("v1/quotas/check?provider=" + node.id, { allowed: true });
    const root = "v1/registered-keys",
      t = "/api/v1/registered-keys/[id]";
    for (const mode of ["revoke", "delete"]) {
      const info = await post(
        root,
        { name: "tester", provider: node.id, idempotencyKey: "local-" + mode, hourlyBudget: 1 },
        { name: "tester" }
      );
      test(Boolean(info.keyId && info.key), "registration needs keyId and key");
      if (!info.keyId) continue;
      const p = root + "/" + info.keyId;
      await get(p, { "key.name": "tester", "key.hourlyBudget": 1 }, t);
      if (mode === "revoke") await post(p + "/revoke", {}, { success: true }, t + "/revoke");
      else await del(p, t);
      await get(p, { "key.isActive": false }, t);
    }
  });
  await group("local", async () => {
    for (const p of [
      "models",
      "pricing/sync",
      "settings/models-dev?action=status",
      "audit",
      "evals",
      "openapi/spec",
      "v1",
    ])
      await get(p);
    await post(
      "v1/chat/completions",
      {
        model: "bench/synthetic",
        messages: [{ role: "user", content: "paired-chat" }],
        stream: false,
      },
      { "choices.0.message.content": "ok-paired-chat" }
    );
    await post(
      "v1/messages/count_tokens",
      { model: "bench/synthetic", messages: [{ role: "user", content: "hello" }] },
      { input_tokens: 2 }
    );
    await post("usage/provider-limits", {}, { intervalMinutes: 70 });
  });
  await group("formats", async () => {
    const model = "bench/synthetic";
    const messages = (content) => [{ role: "user", content }];
    await post(
      "v1/completions",
      { model, prompt: "legacy", stream: false },
      { "choices.0.message.content": "ok-legacy" }
    );
    await post(
      "v1/messages",
      { model, messages: messages("claude"), max_tokens: 64, stream: false },
      { "content.0.text": "ok-claude" }
    );
    await post(
      "v1/api/chat",
      { model, messages: messages("ollama"), stream: true },
      { "message.content": "ok-ollama", done: true }
    );
    await post(
      "v1beta/models/bench/synthetic:generateContent",
      {
        generationConfig: { stream: false },
        contents: [{ role: "user", parts: [{ text: "gemini" }] }],
      },
      { "choices.0.message.content": "ok-gemini" },
      "/api/v1beta/models/[...path]"
    );
    await post(
      "v1beta/models/bench/synthetic:streamGenerateContent",
      { contents: [{ role: "user", parts: [{ text: "gemini-stream" }] }] },
      { content: "ok-gemini-stream", done: true },
      "/api/v1beta/models/[...path]"
    );
    await post("v1/embeddings", { model, input: "sample" }, { "data.0.embedding": [0.25, 0.75] });
    await post("providers/validate", { provider: node.id, apiKey: "test-only" }, { valid: true });
  });
  await group("cli defaults", async () => {
    for (const name of ["claude", "cline", "codex", "droid", "kilo", "openclaw"])
      await get("cli-tools/" + name + "-settings");
    await get("cli-tools/codex-profiles", { profiles: [] });
    await get("cli-tools/openclaw/auto-order", { "provider.allow_fallbacks": true });
    await get("cli-tools/backups");
    await get("sync/cloud", { enabled: false });
    await get("settings/export-json", {
      "settings.usageTokenBuffer": 42,
      "settings.password": undefined,
      "settings.requireLogin": undefined,
      "providerConnections.length": 1,
    });
  });
  await group("local dashboard tools", async () => {
    await get("init", { text: "Initialized" });
    await post(
      "openapi/try",
      { method: "GET", path: "/api/init" },
      { status: 200, body: "Initialized" }
    );
    await post(
      "settings/models-dev",
      { action: "stop" },
      { success: true, message: "Periodic sync stopped" }
    );
    await api("DELETE", "pricing/sync", undefined, {
      success: true,
      message: "Synced pricing data cleared",
    });
    const suiteId = "golden-set";
    await get(
      "evals/" + suiteId,
      { id: suiteId, "cases.length": 10, "cases.0.expected.value": "hello" },
      "/api/evals/[suiteId]"
    );
    await api(
      "GET",
      "evals/no-suite",
      undefined,
      { error: "Suite not found: no-suite" },
      404,
      "/api/evals/[suiteId]"
    );
    await post(
      "evals",
      { suiteId: " golden-set ", outputs: { "gs-01": "HELLO world", "gs-04": '{"status": "ok"}' } },
      {
        suiteId,
        "summary.total": 10,
        "summary.passed": 2,
        "summary.passRate": 20,
        "results.0.passed": true,
        "results.3.passed": true,
      }
    );
    await api("POST", "evals", { suiteId, outputs: { a: 1 } }, {}, 400);
    await api("POST", "evals", { suiteId: " ", outputs: {} }, {}, 400);
    await api(
      "POST",
      "evals",
      { suiteId: "no-suite", outputs: {} },
      { error: "Suite not found: no-suite" },
      500
    );
  });
  await group("more", async () => {
    await get("/.well-known/agent.json", { name: "OmniRoute AI Gateway" });
    for (const method of ["GET", "POST"])
      await api(method, "rate-limit?provider=bench", undefined, {}, 308);
    await post(
      "policies",
      { action: "unlock", identifier: "fixture" },
      { success: true, action: "unlocked" }
    );
    await get("logs/export?hours=6&type=proxy-logs", { hours: 6, type: "proxy-logs" });
    await api("DELETE", "cache/entries?model=not-cached", undefined, { ok: true, deleted: 0 });
    const file = "3_req_openai.json",
      content = '{"model":"local-test"}';
    await post("translator/save", { file, content }, { success: true });
    await get("translator/load?file=" + file, { success: true, content });
    for (const p of ["mcp/stream", "mcp/sse"])
      for (const method of p.endsWith("stream") ? ["GET", "POST", "DELETE"] : ["GET", "POST"]) {
        await api(
          method,
          p,
          method === "POST" ? { jsonrpc: "2.0", method: "ping", id: 1 } : undefined,
          {},
          503
        );
      }
  });
  await cliChecks({ api, get, post, put, base, home, group, test });
  await group("maintenance", async () => {
    await post(
      "provider-nodes/validate",
      { baseUrl: upstream + "/v1", apiKey: "test-only" },
      { valid: true }
    );
    await post("models/availability", { provider: node.id, model: "synthetic" }, { success: true });
    await post("settings/proxies/migrate", { force: false });
    await api(
      "PATCH",
      "resilience",
      { defaults: { requestsPerMinute: 123 } },
      { ok: true, "defaults.requestsPerMinute": 123 }
    );
    await invalid("resilience", { defaults: { requestsPerMinute: -1 } }, "PATCH");
    await get("resilience", {
      "defaults.requestsPerMinute": 123,
      "defaults.minTimeBetweenRequests": 200,
      "defaults.concurrentRequests": 10,
      "profiles.apikey.circuitBreakerThreshold": 5,
      "profiles.oauth.circuitBreakerReset": 60000,
    });
    await post("resilience/reset", {}, { ok: true });
    await api("DELETE", "monitoring/health", undefined, { success: true });
    await post("settings/purge-logs", {});
    await get("pricing/models");
    await get("cli-tools/status");
    await get("cli-tools/runtime/codex", {}, "/api/cli-tools/runtime/[toolId]");
    await get("acp/agents", { "summary.custom": 0 });
    await post(
      "acp/agents",
      {
        id: "omni-test",
        name: "Local agent",
        binary: "omniroute-nonexistent-fixture",
        versionCommand: "omniroute-nonexistent-fixture --version",
      },
      { "added.id": "omni-test" }
    );
    await get("acp/agents", { "summary.custom": 1 });
    await api("DELETE", "acp/agents?id=omni-test", undefined, { removed: "omni-test" });
    await get("acp/agents", { "summary.custom": 0 });
  });
  await inference({
    observations,
    native,
    uploadOK,
    api,
    post,
    group,
    node,
    cookie,
    checks,
    base,
    test,
  });
  await group("log details", async () => {
    const [entry] = await get("usage/call-logs?status=ok&limit=1", {
      "0.status": 200,
      "0.method": "POST",
    });
    const template = "/api/usage/call-logs/[id]";
    if (entry?.id)
      await get(
        "usage/call-logs/" + entry.id,
        {
          id: entry.id,
          status: 200,
          path: entry.path,
          model: entry.model,
          "tokens.in": entry.tokens.in,
          "tokens.out": entry.tokens.out,
        },
        template
      );
    await api(
      "GET",
      "usage/call-logs/unknown",
      undefined,
      { error: "Log not found" },
      404,
      template
    );
    await get("version-manager/status", { length: 0 });
  });
  await protocols({ group, api, post, get, test, checks, base, cookie });
  await storageChecks({
    observations,
    native,
    base,
    cookie,
    api,
    get,
    post,
    put,
    checks,
    test,
    group,
  });
  await group("cleanup", async () => {
    await del("providers/" + connection.id, "/api/providers/[id]");
    await get("providers", { "connections.length": 0 });
    await put(
      "provider-nodes/" + node.id,
      { name: "Changed provider", prefix: "bench", apiType: "chat", baseUrl: upstream + "/v1" },
      {},
      "/api/provider-nodes/[id]"
    );
    await get("provider-nodes", { "nodes.0.name": "Changed provider" });
    await del("provider-nodes/" + node.id, "/api/provider-nodes/[id]");
    await get("provider-nodes", { "nodes.length": 0 });
    await post("sync/initialize", {}, { success: true, modelSyncEnabled: true });
    await get("sync/initialize", { initialized: true, modelSyncInitialized: true });
  });
  for (const p of [
    "cache/stats",
    "settings/cache-metrics",
    "combos/metrics",
    "usage/proxy-logs",
    "settings/lkgp-cache",
    "cache",
  ])
    await del(p);
  await post("auth/logout", {});
  await get("auth/status", { authenticated: false });
  assert.deepEqual(problems, []);
  console.log("Paired checks", checks.length);
  return { checks, problems, observations };
}

export async function preflight(base, cookie) {
  const result = [];
  for (const line of readFileSync("rust/methods.csv", "utf8").trim().split("\n").slice(1)) {
    const [route, methods] = line.split(",");
    if (!methods.includes("OPTIONS")) continue;
    const path = route.replace("[provider]", "bench").replace("[...path]", "sample");
    const method = methods.includes("POST") ? "POST" : "GET";
    const r = await fetch(base + path, {
      method: "OPTIONS",
      headers: { cookie, origin: base, "access-control-request-method": method },
      redirect: "manual",
      signal: AbortSignal.timeout(5000),
    });
    const allowed = (r.headers.get("access-control-allow-methods") ?? "").split(/,\s*/);
    const origin = r.headers.get("access-control-allow-origin");
    result.push({
      route,
      status: r.status,
      allows: allowed.includes(method),
      origin: origin === "*" || origin === base,
      empty: (await r.text()) === "",
    });
  }
  return result;
}

// Pin the documented deviations. A new status mismatch or lost test must fail CI.
export function verifyPaired({ extra, options, overlay }) {
  const reportIsLocal = !!overlay;
  const { ts, rust } = extra;
  assert.equal(rust.observations.audioFileForwarded, true);
  assert.equal(typeof ts.observations.audioFileForwarded, "boolean");
  assert.equal(rust.observations.archiveHasDatabase, true);
  assert.equal(typeof ts.observations.archiveHasDatabase, "boolean");
  for (const data of [ts, rust]) {
    assert.deepEqual(data.problems, []);
    assert.equal(data.checks.length, 316);
  }
  if (reportIsLocal) {
    assert.deepEqual(ts.observations, rust.observations);
    assert.deepEqual(ts.checks, rust.checks);
  }
  let memoryErrors = 0;
  for (const [i, reference] of ts.checks.entries()) {
    const native = rust.checks[i];
    if (
      reference.action === "POST /api/v1/audio/transcriptions" &&
      !ts.observations.audioFileForwarded
    ) {
      assert.equal(reference.status, 400);
      assert.deepEqual(native, { ...reference, status: 200, fields: ["text"] });
    } else if (reference.action === "PUT /api/settings/memory" && reference.status === 500) {
      assert.deepEqual(native, { ...reference, status: 400, fields: ["error"] });
      memoryErrors++;
    } else assert.deepEqual(native, reference, reference.action);
  }
  assert.equal(memoryErrors, reportIsLocal ? 0 : 3);
  assert.equal(options.ts.length, 25);
  assert.equal(options.rust.length, 25);
  assert.equal(new Set(options.ts.map((row) => row.route)).size, 25);
  for (const [i, entry] of options.ts.entries()) {
    const { route } = entry;
    const a2a = route === "/a2a";
    assert.deepEqual(entry, {
      route,
      status: a2a ? 204 : 200,
      allows: true,
      origin: !a2a,
      empty: true,
    });
    assert.deepEqual(options.rust[i], entry);
  }
}
