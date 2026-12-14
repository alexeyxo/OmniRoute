import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { SignJWT } from "jose";

export async function freeTier({ api, base, cookie, dbs }) {
  const route = await import("../../src/app/api/free-tier/summary/route.ts");
  const token = await new SignJWT({ authenticated: true })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("1h")
    .sign(new TextEncoder().encode(process.env.JWT_SECRET));
  const path = "free-tier/summary";
  let checks = 0;
  async function compare(query = "", authed = false, method = "GET") {
    const ts = await route[method](
      new Request(base + "/api/" + path + query, {
        method,
        headers: authed ? { cookie: "auth_token=" + token } : {},
      })
    );
    const rs = await api(path + query, { method, headers: authed ? { cookie } : {} });
    assert.equal(rs.status, ts.status);
    comparedResponses(ts, rs);
    for (const k of [
      "access-control-allow-methods",
      "access-control-allow-origin",
      "access-control-allow-headers",
    ])
      assert.equal(rs.headers.get(k), ts.headers.get(k));
    checks++;
    if (method === "OPTIONS") return;
    const a = await ts.json(),
      b = await rs.json();
    for (const obj of [a, b]) {
      assert(Number.isFinite(Date.parse(obj.source.servedAt)));
      delete obj.source.servedAt;
      if (obj.activePromotions) {
        assert(Number.isFinite(Date.parse(obj.activePromotions.asOf)));
        delete obj.activePromotions.asOf;
      }
    }
    if (!authed) {
      assert.equal(b.usedThisMonth, null);
      assert.equal(b.remaining, null);
    }
    const { perModel: want, ...expected } = a,
      { perModel: got, ...actual } = b;
    assert.deepEqual(actual, expected);
    assert.equal(got.length, want.length);
    for (const [i, m] of want.entries()) assert.deepEqual(got[i], m);
    return b;
  }
  await compare("", false, "OPTIONS");
  await compare();
  await compare("?excludeTosAvoid=1");
  const baseline = await compare("", true);
  try {
    for (const db of dbs) {
      db.prepare(
        "INSERT INTO usage_history(provider,model,tokens_input,tokens_output,timestamp) VALUES('test-tier','test',123,45,?),('test-tier','old',55,100,'2020-01-01T00:00:00.000Z')"
      ).run(new Date().toISOString());
      db.prepare(
        "INSERT INTO daily_usage_summary(provider,model,date,total_input_tokens,total_output_tokens) VALUES('test-tier','test',date('now'),40,20)"
      ).run();
    }
    const used = await compare("", true);
    assert.equal(used.usedThisMonth, baseline.usedThisMonth + 228);
    assert.equal(used.remaining, Math.max(0, used.steadyRecurringTokens - used.usedThisMonth));
    await compare();
    const publicReport = await api(path, { headers: { cookie, origin: "https://other.example" } });
    assert.equal(publicReport.status, 200);
    const publicBody = await publicReport.json();
    assert.equal(publicBody.usedThisMonth, null);
    assert.equal(publicBody.remaining, null);
  } finally {
    for (const db of dbs)
      for (const table of ["usage_history", "daily_usage_summary"])
        db.prepare("DELETE FROM " + table + " WHERE provider='test-tier'").run();
  }
  return {
    compare,
    done: () =>
      console.log(
        checks + " paired free tier responses, current month usage and anonymous redaction passed"
      ),
  };
}
