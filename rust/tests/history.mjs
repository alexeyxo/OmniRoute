import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";

export async function checkHistory({ base, api, cookie, dbs }) {
  const daily = "usage/requests-by-provider-date",
    latency = "usage/model-latency-stats";
  const now = Date.now(),
    day = 86400000,
    recent = new Date(now - 8 * day).toISOString().slice(0, 10);
  const near = (offset) => new Date(now - offset * 1000).toISOString();
  const midnight = new Date(recent + "T00:00:00.000Z").getTime();
  const events = [
    ["TraceA", "fast", 1, 1000, 200, 4, 60, 1, near(10)],
    ["TraceA", "fast", 1, 1900, 900, 8, 12, 100, near(20)],
    ["TraceA", "fast", 0, 1400, 100, 1, 80, 0, near(30)],
    ["TraceA", "fast", 1, 0, 0, 1, 0, 0, near(40)],
    ["TraceB", "slow", 0, 1600, 0, 10, 200, 0, near(15)],
    ["TraceB", "slow", 0, 120, 70, 10, 200, 0, near(16)],
    ["TraceB", "slow", 0, 700, 200, 12, 9999, 0, near(17)],
    ["tracea", "late", 1, 100, 0, 30, 3, 0, new Date(midnight - 3600000).toISOString()],
    ["TraceA", "late", 1, 200, 0, 70, 9, 0, new Date(midnight + 3600000).toISOString()],
    ["TraceA", "late", 1, 400, 0, 999, 999, 0, "2001-02-03T15:00:00.000Z"],
  ];
  let checks = 0;
  async function both(path, query = "", status = 200) {
    const { GET } = await import("../../src/app/api/" + path + "/route.ts");
    const url = path + query;
    const opts = { headers: { cookie } };
    const expected = await GET(new Request(base + "/api/" + url, opts));
    const actual = await api(url, opts);
    const want = await expected.json(),
      got = await actual.json();
    assert.equal(expected.status, status, url + " TS " + JSON.stringify(want).slice(0, 110));
    assert.equal(actual.status, status, url + " Rust " + JSON.stringify(got).slice(0, 110));
    comparedResponses(expected, actual);
    if (status === 200 && path === latency) {
      for (const report of [want, got]) {
        assert.ok(Math.abs(Date.now() - Date.parse(report.generatedAt)) < 60000);
        delete report.generatedAt;
      }
    }
    assert.deepEqual(got, want);
    checks++;
    return got;
  }
  for (const path of [daily, latency]) {
    assert.equal((await api(path)).status, 401);
    await both(path);
  }
  try {
    for (const db of dbs) {
      const insert = db.prepare(
        "INSERT INTO usage_history(provider,model,success,latency_ms,ttft_ms,tokens_input,tokens_output,tokens_reasoning,timestamp) VALUES(?,?,?,?,?,?,?,?,?)"
      );
      for (const row of events) insert.run(...row);
      db.exec(
        "INSERT INTO daily_usage_summary(date,provider,model,total_requests,total_input_tokens,total_output_tokens) VALUES ('2001-02-03','TraceA','late',7,55,44), ('" +
          recent +
          "','TraceA','late',99,999,999)"
      );
    }
    for (const query of [
      "",
      "?range=all",
      "?range=1d",
      "?range=90d",
      "?range=ytd",
      "?timeZone=America/New_York",
      "?date=" + recent,
      "?date=" + recent + "&timeZone=Europe/Moscow",
      "?startDate=" + recent + "&endDate=" + recent + "T03:00:00.000Z",
    ])
      await both(daily, query);
    const old = await both(daily, "?date=2001-02-03&timeZone=Pacific/Kiritimati");
    assert.deepEqual(old.rows, [
      {
        date: "2001-02-03",
        provider: "tracea",
        requests: 7,
        promptTokens: 55,
        completionTokens: 44,
        totalTokens: 99,
      },
    ]);
    for (const query of ["?timeZone=not_a_zone", "?date=2026-02-29", "?date=2026-1-1"])
      await both(daily, query, 400);
    for (const query of [
      "",
      "?windowHours=0.5",
      "?minSamples=3",
      "?minSamples=4",
      "?maxRows=2",
      "?provider=TraceA",
      "?model=slow",
      "?provider=TraceB&model=fast",
    ])
      await both(latency, query);
    for (const query of [
      "?windowHours=0",
      "?windowHours=721",
      "?windowHours=foo",
      "?maxRows=50001",
      "?minSamples=0.5",
      "?model=%20",
      "?provider=" + "a".repeat(65),
    ])
      await both(latency, query, 400);
  } finally {
    for (const db of dbs)
      db.exec(
        "DELETE FROM usage_history WHERE provider IN ('TraceA','TraceB','tracea'); DELETE FROM daily_usage_summary WHERE provider='TraceA'"
      );
  }
  console.log(checks + " daily usage and latency responses match TypeScript");
}
