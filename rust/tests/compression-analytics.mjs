import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";

export async function checkCompressionAnalytics({ base, api, cookie, dbs }) {
  const routes = {
    "analytics/compression": await import("../../src/app/api/analytics/compression/route.ts"),
    "context/analytics": await import("../../src/app/api/context/analytics/route.ts"),
    "context/analytics/engine": await import("../../src/app/api/context/analytics/engine/route.ts"),
  };
  const engine = "context/analytics/engine";
  const pair = ["analytics/compression", "context/analytics"];
  let compared = 0;
  async function check(path, query = "", status = 200) {
    const options = { headers: { cookie } };
    const req = new Request(base + "/api/" + path + query, options);
    const ref = await routes[path].GET(req);
    const rust = await api(path + query, options);
    assert.equal(ref.status, status, path + query);
    assert.equal(rust.status, status, path + query);
    comparedResponses(ref, rust);
    const actual = await rust.json(),
      expected = await ref.json();
    if (expected.requestId) {
      assert.match(actual.requestId, /^[0-9a-f-]{36}$/);
      expected.requestId = actual.requestId;
    }
    assert.deepEqual(actual, expected);
    compared++;
    return actual;
  }
  for (const path of Object.keys(routes)) assert.equal((await api(path)).status, 401);
  await check(engine, "", 400);
  await check(engine, "?engineId=lite");
  for (const path of pair) {
    await check(path);
    await check(path, "?tokenWindow=session");
    await check(path, "?tokenWindow=invalid", 400);
  }
  const ago = (h) => new Date(Date.now() - h * 3600000).toISOString();
  const counts = JSON.stringify({
    messages: 5,
    tools: 4,
    mcp: 3,
    skills: 2,
    memory: 7,
    context: 6,
    deferred: 10,
  });
  try {
    for (const db of dbs) {
      const add =
        db.prepare(`INSERT INTO compression_analytics(timestamp,mode,provider,engine,compression_combo_id,request_id,original_tokens,compressed_tokens,tokens_saved,duration_ms,skip_reason,receipt_source,actual_prompt_tokens,actual_completion_tokens,actual_total_tokens,actual_cache_read_tokens,actual_cache_write_tokens,estimated_usd_saved,validation_fallback,mcp_description_tokens_saved)
        VALUES(?,?,?,?,?,?,?,?,?,?,?, ?,10,2,12,1,4,0.007,1,3)`);
      add.run(ago(1), "stacked", "a", "lite", "c", "ca-stack", 130, 80, 50, 24, null, "reported");
      add.run(ago(2), "stacked", "a", null, "c", "ca-skip", 100, 100, 0, 19, "unchanged", null);
      add.run(ago(3), "other", null, null, null, "ca-skip2", 1, 1, 0, 1, "short", null);
      add.run(ago(4), "lite", null, null, null, "ca-legacy", 12, 10, 2, 25, null, "estimated");
      add.run(ago(29), "lite", "a", null, null, "ca-2d", 15, 13, 2, 8, null, "reported");
      add.run(ago(220), "lite", "b", "rtk", "d", "ca-10d", 0, 0, 0, null, null, null);
      add.run(ago(950), "lite", "b", "rtk", "d", "ca-40d", 12, 13, -1, 11, null, "estimated");
      const insert = db.prepare(
        "INSERT INTO compression_engine_breakdown(timestamp,request_id,engine,original_tokens,compressed_tokens,tokens_saved) VALUES(?,'ca-stack',?,?,?,?)"
      );
      insert.run(ago(1), "lite", 130, 115, 15);
      insert.run(ago(1), "rtk", 115, 80, 35);
      const log = db.prepare(
        "INSERT INTO call_logs(id,timestamp,session_tag,status,request_type,context_token_counts,tokens_out) VALUES(?,?,?,?,?,?,?)"
      );
      log.run("ca-one", ago(2), "latest", 200, null, counts, 7);
      log.run("ca-two", ago(0.5), "latest", 201, "chat", '{"messages":4}', 8);
      log.run("ca-old", ago(36), "prior", 200, null, counts, 2);
      log.run("ca-expired", ago(250), "prior", 200, null, counts, 4);
      log.run("ca-failure", ago(0.1), "ignore", 400, null, counts, 55);
      log.run("ca-attempt", ago(0.2), "wire", 200, "upstream_http_attempt", counts, 55);
      log.run("ca-missing", ago(0.3), "no-measurement", 200, null, null, 55);
    }
    for (const path of pair) {
      for (const since of ["24h", "7d", "30d", "all", "bad"]) await check(path, "?since=" + since);
      for (const scope of ["session", "day", "week"]) {
        const { tokenBreakdown } = await check(path, "?tokenWindow=" + scope);
        assert.equal(tokenBreakdown.requests, scope === "week" ? 3 : 2);
        assert.equal(tokenBreakdown.totals.input, scope === "week" ? 58 : 31);
      }
    }
    for (const name of ["rtk", "lite", "unknown"]) {
      for (const days of ["0", "1.7", "7", "45", "oops"])
        await check(engine, "?engineId=" + name + "&days=" + days);
    }
    const lite = await check(engine, "?engineId=lite&days=1");
    assert.equal(lite.runs, 2);
    assert.equal(lite.tokensSaved, 17);
    console.log(
      compared + " paired compression analytics, stacked engine and token window responses passed"
    );
  } finally {
    for (const db of dbs)
      db.exec(
        "DELETE FROM call_logs WHERE id LIKE 'ca-%';DELETE FROM compression_analytics WHERE request_id LIKE 'ca-%';DELETE FROM compression_engine_breakdown WHERE request_id='ca-stack';"
      );
  }
}

export async function checkMeasuredContext({ api, headers, base, received, create }) {
  const { measureContextTokenCounts } =
    await import("../../open-sse/handlers/chatCore/contextTokenMeasurement.ts");
  const { key } = await create("keys", { name: "Context measurements" });
  const secret = await create("keys", { name: "Context privacy", noLog: true });
  const examples = [
    {
      messages: [
        { role: "system", content: "中文 😅\n 東京" },
        { role: "user", content: 'speak "now"' },
      ],
      tools: [
        { type: "function", function: { name: "mcp__demo__test" } },
        { type: "function", function: { name: "get_city" } },
        { type: "function", function: { name: "slow_lookup", defer_loading: true } },
      ],
    },
    {
      messages: [
        {
          role: "user",
          content: [
            { type: "text", text: "media fixture" },
            { type: "image_url", image_url: { url: "data:image/png;base64," + "A".repeat(12000) } },
            { type: "input_file", file_data: "data:application/pdf;base64,AA==" },
          ],
        },
      ],
      tools: [
        {
          type: "namespace",
          name: "demo",
          tools: [{ name: "fast" }, { name: "rare", defer_loading: true }],
        },
      ],
    },
    {
      messages: [
        { role: "developer", content: "context\t한국어" },
        { role: "user", content: "grouped tools" },
      ],
      tools: [
        { functionDeclarations: [{ name: "mcp__test__lookup" }, { name: "regular" }] },
        { type: "namespace", name: "later", tools: [{ name: "rare", defer_loading: true }] },
      ],
    },
  ];
  const read = async () =>
    (await (await api("context/analytics?tokenWindow=session", { headers })).json()).tokenBreakdown;
  async function ask(key, body) {
    const n = received.length;
    const response = await fetch(base + "/v1/chat/completions", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer " + key,
        "x-session-id": "context-check",
      },
      body: JSON.stringify({ model: "rules/model", ...body }),
    });
    await response.text();
    assert.equal(response.status, 200);
    assert.equal(received.length, n + 1);
    return measureContextTokenCounts(received.at(-1));
  }
  const sum = {};
  for (const [i, body] of examples.entries()) {
    const reference = await ask(key, body);
    for (const [category, n] of Object.entries(reference)) sum[category] = (sum[category] || 0) + n;
    const actual = await read();
    assert.equal(actual.requests, i + 1);
    const { input, output, ...counts } = actual.totals;
    assert.deepEqual(counts, sum);
    assert.equal(input, Object.values(sum).reduce((s, n) => s + n, 0) - sum.deferred);
    assert.equal(output, 3 * (i + 1));
  }
  const before = await read();
  await ask(secret.key, { messages: [{ role: "user", content: "private example" }] });
  assert.deepEqual(await read(), before);
  console.log("3 actual upstream context measurements match TypeScript, private request excluded");
}
