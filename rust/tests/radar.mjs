import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import { DatabaseSync } from "node:sqlite";
import { readFileSync, realpathSync } from "node:fs";
import { join } from "node:path";
import assert from "node:assert/strict";

export async function checkRadar({ api, base, cookie, data, reference }) {
  let checks = 0;
  async function compare(path, method = "GET", body, status = 200) {
    const opts = {
      method,
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify(body),
    };
    const handlers = await import("../../src/app/api/radar/" + path.split("?")[0] + "/route.ts");
    const ref = await handlers[method](new Request(base + "/api/radar/" + path, opts));
    const got = await api("radar/" + path, opts);
    assert.equal(ref.status, status, path);
    assert.equal(got.status, status, path);
    comparedResponses(ref, got);
    for (const header of [
      "access-control-allow-methods",
      "access-control-allow-headers",
      ...(method === "POST" ? [] : ["cache-control"]),
    ])
      assert.equal(got.headers.get(header), ref.headers.get(header), path + " " + header);
    // The native dashboard middleware also forbids caching writes.
    if (method === "POST") {
      assert.equal(ref.headers.get("cache-control"), null);
      assert.equal(got.headers.get("cache-control"), "no-store");
    }
    checks++;
    if (method === "OPTIONS") {
      assert.equal(await got.text(), await ref.text());
      return;
    }
    const expected = await ref.json(),
      actual = await got.json();
    for (const result of [expected, actual]) {
      for (const state of result.states ?? []) {
        assert(Number.isFinite(Date.parse(state.updatedAt)));
        state.updatedAt = "timestamp";
      }
    }
    assert.deepEqual(actual, expected);
  }
  const path = "local-model-state";
  for (const surface of [
    "catalog",
    "settings",
    "status",
    "intel",
    "offers",
    "promotions",
    "referrals",
    path,
  ]) {
    await compare(surface, "OPTIONS", undefined, 204);
    await compare(surface);
  }
  const key = { provider: "example", modelId: "test/x" };
  await compare(path, "PATCH", { ...key, displayName: "  Name  ", enabled: false });
  await compare(path, "PATCH", { ...key, enabled: null });
  await compare(path, "PUT", { ...key, tombstoned: true });
  await compare(path + "?provider=example&modelId=test%2Fx", "DELETE");
  await compare(path);
  await compare(path, "PUT", { ...key, tombstoned: false });
  await compare(path, "PATCH", { ...key, enabled: 0 }, 400);
  await compare(path, "PATCH", { ...key, displayName: "a".repeat(5000) }, 413);
  await compare("settings", "POST", { optIn: 0 }, 400);
  await compare("settings", "POST", {}, 400);
  await compare("settings", "POST", { optIn: false });
  // Seed only test databases. Never start the upstream background scheduler.
  const { getDbInstance } = await import("../../src/lib/db/core.ts");
  const dbs = [new DatabaseSync(join(data, "storage.sqlite")), getDbInstance()];
  assert.equal(
    dbs[1].prepare("PRAGMA database_list").get().file,
    realpathSync(join(reference, "storage.sqlite"))
  );
  const { freeTier } = await import("./free-tier.mjs");
  const summary = await freeTier({ base, api, cookie, dbs });
  const now = new Date().toISOString();
  const fixture = (kind) =>
    JSON.parse(
      readFileSync(
        new URL("../../tests/fixtures/radar-" + kind + "-canonical.json", import.meta.url)
      )
    );
  const referral = {
    provider: "example",
    kind: "campanha",
    url: "https://example.org/path",
    isDefault: false,
    requiredAction: null,
    validUntil: null,
  };
  const referrals = {
    feed: "omniroute-radar-referrals",
    schemaVersion: 1,
    generatedAt: now,
    referrals: {
      fixed: [],
      campaigns: [referral, { ...referral, validUntil: "2000-01-01T00:00:00Z" }],
    },
  };
  try {
    for (const db of dbs) {
      db.exec(
        "UPDATE radar_settings SET opt_in=1,star_gate_mode='enforce',star_gate_enforce_after='2099-01-01T00:00:00Z' WHERE id=1"
      );
      db.prepare(
        "INSERT INTO radar_referrals_cache(id,generated_at,tier,payload,signature,fetched_at) VALUES(1,?,'live',?,'fixture',?)"
      ).run(now, JSON.stringify(referrals), now);
      const catalog = fixture("feed");
      db.prepare(
        "INSERT INTO radar_feed_cache(id,version,generated_at,tier,payload,signature,fetched_at) VALUES(1,?,?,?,?,'fixture',?)"
      ).run(catalog.version, catalog.generatedAt, catalog.tier, JSON.stringify(catalog), now);
      for (const kind of ["intel", "offers", "promotions"]) {
        const body = fixture(kind);
        if (kind === "promotions") body.promotions.push({ id: "invalid" });
        if (kind === "offers") {
          body.offers[0].validUntil = "2099-01-01T00:00:00Z";
          body.offers[1].validUntil = "2000-01-01T00:00:00Z";
        }
        const extra =
          kind === "intel" ? ",tier,supporter_identity" : kind === "offers" ? ",tier" : "";
        const values = kind === "intel" ? ",'live','example'" : kind === "offers" ? ",'live'" : "";
        db.prepare(
          "INSERT INTO radar_" +
            kind +
            "_cache(id,version,payload,signature,fetched_at" +
            extra +
            ") VALUES(1,?,?,'fixture',?" +
            values +
            ")"
        ).run(body.version, JSON.stringify(body), now);
      }
    }
    const { provider, modelId } = fixture("feed").models[0];
    await compare(path, "PATCH", {
      provider,
      modelId,
      displayName: "Local override",
      enabled: false,
    });
    await compare("catalog");
    await summary.compare();
    await summary.compare("?excludeTosAvoid=1", true);
    for (const db of dbs)
      db.exec("UPDATE radar_feed_cache SET generated_at='2099-12-10T00:00:00Z'");
    await compare("catalog");
    await summary.compare();
    await summary.compare("?excludeTosAvoid=1", true);
    await compare(path, "PUT", { provider, modelId, tombstoned: true });
    await compare("catalog");
    await summary.compare();
    await summary.compare("?excludeTosAvoid=1", true);
    for (const route of ["status", "intel", "offers", "promotions", "referrals"])
      await compare(route);
    for (const db of dbs)
      db.exec(
        "UPDATE radar_intel_cache SET payload='invalid';UPDATE radar_offers_cache SET version='mismatch'"
      );
    for (const route of ["intel", "offers"]) await compare(route);
    await compare("settings", "POST", { optIn: false });
    for (const route of ["status", "promotions", "settings"]) await compare(route);
    for (const db of dbs)
      for (const kind of ["intel", "offers", "referrals", "promotions", "feed"])
        assert.equal(db.prepare("SELECT COUNT(*) n FROM radar_" + kind + "_cache").get().n, 0);
  } finally {
    dbs[0].close();
  }
  summary.done();
  console.log(checks, "local Radar responses match TypeScript");
}
