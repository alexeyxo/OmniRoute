import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";

export async function checkModelLocks({
  base,
  api,
  headers,
  chat,
  provider,
  connectionId,
  received,
}) {
  const path = "resilience/model-cooldowns";
  const handlers = await import("../../src/app/api/resilience/model-cooldowns/route.ts");
  const { lockModel } = await import("../../open-sse/services/accountFallback.ts");
  let checks = 0;
  async function both(body, status = 200) {
    const method = body === undefined ? "GET" : "DELETE";
    const options = {
      headers,
      method,
      body: typeof body === "string" ? body : JSON.stringify(body),
    };
    const want = await handlers[method](new Request(base + "/api/" + path, options));
    const got = await api(path, options);
    const pair = [await want.json(), await got.json()];
    assert.equal(want.status, status, JSON.stringify(pair[0]));
    assert.equal(got.status, status, JSON.stringify(pair[1]));
    comparedResponses(want, got);
    for (const response of pair) {
      for (const row of response.items ?? []) {
        assert(row.remainingMs > 110000 && row.remainingMs <= 120000);
        delete row.remainingMs;
      }
    }
    assert.deepEqual(pair[1], pair[0]);
    checks++;
    return pair[1];
  }
  const send = (model, content) =>
    chat({ model: "rules/" + model, messages: [{ role: "user", content }] });
  assert.equal((await api(path)).status, 401);
  await both();
  for (const bad of [
    "{",
    null,
    {},
    { all: 1 },
    { provider: true, model: 7 },
    { provider: "  ", model: "model" },
  ])
    await both(bad, 400);
  for (const message of [
    "File file-1 not found",
    "No endpoints found that support the requested tools",
  ]) {
    const r = await send("model", message);
    assert.equal(r.status, 404);
    assert.deepEqual(await r.json(), { error: { message } });
    assert.deepEqual(await both(), { items: [] });
  }
  const report = async (message, status) => {
    const r = await send("model", message);
    assert.equal(r.status, status);
    assert.deepEqual(await r.json(), { error: { message } });
    lockModel(provider, connectionId, "model", "model_not_found", 120000);
    assert.equal((await both()).items.length, 1);
    const health = await (
      await api("resilience/connections?provider=" + encodeURIComponent(provider), { headers })
    ).json();
    const row = health.connections.find((c) => c.id === connectionId);
    assert.equal(row.lockouts.length, 1);
    assert.equal(row.lockouts[0].model, "model");
    assert.equal(row.lockouts[0].reason, "model_not_found");
    assert.ok(row.lockouts[0].remainingMs > 110000 && row.lockouts[0].remainingMs <= 120000);
    const before = received.length;
    assert.equal((await send("model", "blocked")).status, 503);
    assert.equal(received.length, before);
    assert.equal((await send("other", "untouched")).status, 200);
  };
  await report("Model not found", 404);
  assert.equal((await both({ provider, model: "unknown" })).removed, false);
  assert.equal((await both({ provider, model: " model " })).removed, true);
  await report("Model model is not supported", 400);
  const pathHealth = "providers/health-autopilot";
  const res = await api(pathHealth + "?provider=" + encodeURIComponent(provider), { headers });
  assert.equal(res.status, 200);
  const action = (await res.json()).providers
    .flatMap((p) => p.issues.flatMap((i) => i.actions))
    .find((a) => a.type === "clear_model_lockout");
  assert.deepEqual(action.target, { provider, connectionId, model: "model" });
  const clear = () =>
    api(pathHealth + "/actions", {
      headers,
      method: "POST",
      body: JSON.stringify({ ...action, confirm: true }),
    });
  const unlocked = await clear();
  assert.equal(unlocked.status, 200);
  assert.deepEqual((await unlocked.json()).changed, { removed: true });
  assert.equal((await clear()).status, 404);
  assert.equal((await send("model", "recovered")).status, 200);
  const { clearAllModelLockouts } = await import("../../open-sse/services/accountFallback.ts");
  clearAllModelLockouts();
  await report("Model not found", 404);
  await both({ all: true });
  await both();
  assert.equal((await send("model", "available")).status, 200);
  console.log(checks + " model cooldown responses match TypeScript, isolation and reset passed");
}
