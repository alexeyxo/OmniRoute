import assert from "node:assert/strict";
export async function checkSettingsView({ cookie, api, base, dbs, password }) {
  const ts = await import("../../src/app/api/settings/route.ts");
  const headers = { cookie, "content-type": "application/json" };
  const request = (options = {}) => api("settings", { headers, ...options });
  const first = await request();
  assert.equal(first.status, 200);
  const before = await first.json();
  const reference = await ts.GET(new Request(base + "/api/settings", { headers }));
  assert.equal(reference.status, 200);
  const expected = await reference.json();
  const comparable = (v) => {
    const fields = { ...v };
    for (const key of [
      "machineId",
      "apiPort",
      "dashboardPort",
      "runtimePorts",
      "settingsRevision",
      "codex_catalog_revalidated_version",
      "codexConnectionDefaultsMigrationV1",
    ])
      delete fields[key];
    return fields;
  };
  const actual = comparable(before),
    wanted = comparable(expected);
  assert.deepEqual(Object.keys(actual).sort(), Object.keys(wanted).sort());
  for (const key of Object.keys(actual)) assert.deepEqual(actual[key], wanted[key], key);
  assert.equal(before.apiPort, Number(new URL(base).port));
  assert.equal(before.runtimePorts.apiPort, before.apiPort);
  assert.equal(first.headers.get("etag"), String(before.settingsRevision));
  assert.equal(first.headers.get("cache-control"), "no-store");
  const patch = (obj, extra = {}) =>
    request({ method: "PATCH", headers: { ...headers, ...extra }, body: JSON.stringify(obj) });
  const rev = before.settingsRevision;
  const changes = await Promise.all(
    [1, 2].map((n) => patch({ stickyRoundRobinLimit: n, expectedRevision: rev }))
  );
  assert.deepEqual(changes.map((r) => r.status).sort(), [200, 409]);
  const conflict = changes.find((r) => r.status === 409);
  assert.equal(conflict.headers.get("etag"), String(rev + 1));
  assert.equal((await conflict.json()).error.currentRevision, rev + 1);
  assert.equal(
    (await patch({ stickyRoundRobinLimit: 1 }, { "if-match": 'W/"' + rev + '"' })).status,
    409
  );
  const key = "oidcClientSecret";
  const secret = "fixture-settings-only";
  const saved = await patch({
    [key]: secret,
    currentPassword: password,
    _settingsRevision: 33333,
    revokedDashboardSessions: ["bogus"],
    sessionsValidAfter: 999999,
  });
  assert.equal(saved.status, 200);
  const stored = () =>
    dbs[0].prepare("SELECT value FROM key_value WHERE namespace='settings' AND key=?").get(key)
      .value;
  const encrypted = stored();
  assert(!encrypted.includes(secret));
  assert.equal((await saved.json())[key], "********");
  const read = await (await request()).json();
  assert.equal(read[key], "********");
  assert.equal(read.settingsRevision, rev + 2);
  assert(!Object.hasOwn(read, "_settingsRevision"));
  assert(!Object.hasOwn(read, "revokedDashboardSessions"));
  assert(!Object.hasOwn(read, "sessionsValidAfter"));
  assert.equal((await patch({ [key]: "********" })).status, 200);
  assert.equal(stored(), encrypted);
  assert.equal(
    (
      await (
        await patch({
          [key]: "",
          currentPassword: password,
          stickyRoundRobinLimit: before.stickyRoundRobinLimit,
        })
      ).json()
    )[key],
    ""
  );
  console.log(
    Object.keys(actual).length +
      " settings fields match TypeScript, secret masking and concurrent revision checks passed"
  );
}
