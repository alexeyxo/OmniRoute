import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { SignJWT } from "jose";
export async function checkCombos({ api, base, cookie, dbs }) {
  const jwt = await new SignJWT({ authenticated: true })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("1h")
    .sign(new TextEncoder().encode(process.env.JWT_SECRET));
  const { checkComboForecast } = await import("../../tests/integration/rust-combo-forecast.mjs");
  await checkComboForecast({ base, api, dbs, cookie, jwt });
  const { checkDecisionPreview } = await import("../../tests/integration/rust-combo-preview.mjs");
  await checkDecisionPreview({ api, base, dbs, jwt, cookie });
  const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
  const [rust, ts] = dbs;
  const routes = {};
  for (const path of [
    "auto",
    "export",
    "import",
    "[id]",
    "presets",
    "builder/options",
    "duplicate",
  ])
    routes[path] = await import("../../src/app/api/combos/" + path + "/route.ts");
  const ids = (db) => db.prepare("SELECT id,name FROM combos ORDER BY name").all();
  const byName = (db, name) => ids(db).find((c) => c.name === name)?.id ?? name;
  const clean = (data, db) => {
    const names = new Map(ids(db).map((c) => [c.id, c.name]));
    return JSON.parse(
      JSON.stringify(data, (k, v) => {
        if (
          k === "description" &&
          typeof v === "string" &&
          v.startsWith("auto/") &&
          v.includes(" @ ")
        ) {
          const [name, time] = v.split(" @ ");
          assert.ok(Number.isFinite(Date.parse(time)));
          return name + " @ <time>";
        }
        if (["exportedAt", "updatedAt", "createdAt", "generatedAt"].includes(k)) {
          assert.ok(Number.isFinite(Date.parse(v)));
          return "<timestamp>";
        }
        if (typeof v === "string" && names.has(v)) return "<id:" + names.get(v) + ">";
        return v;
      })
    );
  };
  let n = 0;
  async function pair(path, body, status = 200, name) {
    const method = name ? "PATCH" : body === undefined ? "GET" : "POST";
    const opts = {
      method,
      body: typeof body === "string" ? body : JSON.stringify(body),
      headers: { "content-type": "application/json", cookie },
    };
    const target = (db) => "combos/" + (name ? byName(db, name) : path);
    const id = byName(ts, name);
    const ref = await routes[path.split("?")[0]][method](
      new Request(base + "/api/" + target(ts), {
        ...opts,
        headers: { ...opts.headers, cookie: "auth_token=" + jwt },
      }),
      { params: Promise.resolve({ id }) }
    );
    const got = await api(target(rust), opts);
    comparedResponses(ref, got);
    const label = path + " #" + ++n;
    const results = [];
    for (const [res, db] of [
      [ref, ts],
      [got, rust],
    ]) {
      const data = await res.json();
      assert.equal(
        res.status,
        status,
        label + " " + (res.ok ? "" : JSON.stringify(data).slice(0, 255))
      );
      if (path === "export") {
        const stamp = data._meta.exportedAt.replace(/[:.]/g, "-");
        assert.equal(
          res.headers.get("content-disposition"),
          'attachment; filename="omniroute-combos-' + stamp + '.json"'
        );
        assert(!JSON.stringify(data).includes("private-fixture"));
      }
      results.push(clean(data, db));
    }
    assert.deepEqual(results[1], results[0], label);
    return results[1];
  }
  const load = (combos, mode = "merge", status = 200) => pair("import", { combos, mode }, status);
  const patch = (name, body, status) => pair("[id]", body, status, name);
  const combo = (name, models = ["openai/gpt-4o"], extra = {}) => ({ name, models, ...extra });
  for (const route of ["auto", "duplicate", "import", "export", "presets", "builder/options"])
    assert.equal(
      (
        await api("combos/" + route, {
          method: ["duplicate", "import", "presets"].includes(route) ? "POST" : "GET",
        })
      ).status,
      401
    );
  async function checkAuto() {
    const { combos } = await pair("auto");
    for (const id of new Set([
      "auto",
      "auto/best-coding",
      "auto/best-free",
      "auto/best-vision",
      "auto/llama",
      "auto/claude-opus",
      "auto/chat:pro",
      ...combos.map((c) => c.id),
    ]))
      await pair("auto?id=" + encodeURIComponent(id));
    for (const id of ["", "other", "AUTO"]) await pair("auto?id=" + id, undefined, 400);
    for (const id of ["auto/", "auto/best", "auto/invalid"])
      await pair("auto?id=" + encodeURIComponent(id), undefined, 404);
  }
  await checkAuto();
  await pair("builder/options");
  await pair("export");
  for (const invalid of [
    "{",
    {},
    { combos: [] },
    { mode: "append", combos: [{}] },
    { _meta: { version: "older" }, combos: [{}] },
    { combos: Array(501).fill({}) },
  ])
    await pair("import", invalid, 400);
  for (const bad of [
    [null],
    [combo("auto/best")],
    [combo("bad?")],
    [combo("x", [])],
    [combo("x", ["a"], { strategy: "x" })],
    [combo("x"), combo("x")],
    [combo("x", ["y"]), combo("y", ["x"])],
    [combo("A", ["B"]), combo("B", ["C"]), combo("C", ["D"]), combo("D", ["E"]), combo("E")],
    [combo("x", ["a"], { allowedProviders: ["other"] })],
  ])
    await load(bad, "merge", 400);
  const entry = combo(
    "leaf",
    [
      {
        model: "gpt-4o",
        providerId: "openai",
        connectionId: "private-fixture",
        allowedConnectionIds: ["private-fixture"],
        id: "private-fixture",
      },
      "another/model",
      "another/other",
      "openai/*",
    ],
    {
      config: {
        temperature: 0.2,
        headers: { Authorization: "private-fixture", cookie: "private-fixture", safe: "yes" },
        resetAwareWindow: 7,
        shadowRouting: { targets: [{ model: "p/x", connectionId: "private-fixture" }] },
      },
    }
  );
  await load([
    combo("root", ["leaf", { kind: "combo-ref", comboName: "missing" }]),
    entry,
    combo("dropped"),
    combo("hidden"),
  ]);
  await load([entry, combo("extra")]);
  await pair("export");
  await patch("missing", { description: "no" }, 404);
  await patch("leaf", "{", 400);
  await patch("leaf", {}, 400);
  await patch("leaf", { models: [] }, 400);
  await patch("leaf", { name: "auto/best" }, 400);
  await patch("leaf", { name: "root" }, 400);
  await patch("leaf", { models: ["root"] }, 400);
  await patch("leaf", {
    description: "A draft",
    displayName: " Display ",
    isActive: false,
    context_cache_protection: true,
  });
  await patch("leaf", { description: null, isActive: true, config: { maxRetries: 2 } });
  await patch("hidden", { isHidden: true });
  await patch("extra", {
    strategy: "weighted",
    models: ["leaf", { model: "m", provider: "p", weight: 20 }],
  });
  const file = await pair("export");
  assert(!file.combos.some((c) => c.name === "hidden"));
  for (const db of dbs) {
    db.prepare(
      "INSERT INTO api_keys(id,name,key,machine_id,created_at,allowed_combos) VALUES('combo-grants','test','combo-fixture','local',datetime('now'),?)"
    ).run(JSON.stringify(["leaf", "combo/DROPPED", "other"]));
    db.prepare(
      "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('settings','hidePaidModels','true')"
    ).run();
  }
  invalidateDbCache();
  await pair("export");
  for (const db of dbs)
    db.exec("DELETE FROM key_value WHERE namespace='settings' AND key='hidePaidModels'");
  invalidateDbCache();
  const before = ids(rust);
  await load(
    [combo("first"), combo("invalid", ["x/m"], { allowedProviders: ["p"] })],
    "replace",
    400
  );
  assert.deepEqual(ids(rust), before);
  await load(
    file.combos.filter((c) => c.name !== "dropped"),
    "replace"
  );
  for (const db of dbs)
    assert.deepEqual(
      JSON.parse(
        db.prepare("SELECT allowed_combos FROM api_keys WHERE id='combo-grants'").get()
          .allowed_combos
      ),
      ["leaf", "other"]
    );
  assert(ids(rust).some((c) => c.name === "hidden"));
  await pair("export");
  await pair("builder/options");
  for (const body of ["{", {}, { name: "" }, { name: "auto/llama", strategy: "wrong" }])
    await pair("duplicate", body, 400);
  for (const name of ["invalid", "auto/best", "auto/best-coding", "auto/claude-opus"])
    await pair("duplicate", { name }, 422);
  for (let i = 0; i < 2; i++) await pair("duplicate", { name: "auto/llama" }, 201);
  const provider = "openai-compatible-chat-probe";
  for (const db of dbs) {
    db.prepare(
      "INSERT INTO provider_nodes(id,name,type,api_type,prefix,base_url,created_at,updated_at) VALUES(?, 'Fixture','openai-compatible','chat','lab','http://127.0.0.1:1/v1',datetime('now'),datetime('now'))"
    ).run(provider);
    db.prepare(
      "INSERT INTO provider_connections(id,provider,name,auth_type,api_key,is_active,created_at,updated_at) VALUES('connection',?,'Alpha','apikey','fixture',1,datetime('now'),datetime('now'))"
    ).run(provider);
    for (const [ns, k, v] of [
      [
        "customModels",
        provider,
        [
          { id: "llama-probe", name: "Llama test" },
          { id: "local-hidden", isHidden: true },
        ],
      ],
      [
        "syncedAvailableModels",
        provider + ":connection",
        [{ id: "claude-opus-4-6" }, { id: "gpt-4o", name: "GPT", contextWindow: 33000 }],
      ],
    ])
      db.prepare("INSERT INTO key_value(namespace,key,value) VALUES(?,?,?)").run(
        ns,
        k,
        JSON.stringify(v)
      );
  }
  invalidateDbCache();
  await pair("builder/options");
  await checkAuto();
  for (const name of [
    "auto/claude-opus",
    "auto/best-coding",
    "auto/llama",
    "auto/best-vision",
    "auto/gpt",
    "auto/fast",
    "auto/cheap",
    "auto/chaos",
  ])
    await pair("duplicate", { name, strategy: "weighted" }, 201);
  for (const db of dbs) {
    db.prepare("UPDATE provider_connections SET api_key=NULL WHERE id='connection'").run();
    db.prepare(
      "INSERT INTO provider_connections(id,provider,name,auth_type,access_token,token_expires_at,is_active,created_at,updated_at) VALUES('expired','openai','Expired','oauth','fixture','2000-01-01T00:00:00Z',1,datetime('now'),datetime('now'))"
    ).run();
  }
  invalidateDbCache();
  const keyless = await pair("auto?id=auto");
  assert.equal(keyless.candidateCount, 3);
  assert(keyless.models.every((m) => m.providerId === provider));
  await pair("auto?id=auto%2Fsubscription");
  for (const db of dbs) db.prepare("DELETE FROM provider_connections WHERE id='expired'").run();
  invalidateDbCache();
  await load([combo("with-hidden", [provider + "/local-hidden"])]);
  const builder = await pair("builder/options");
  assert.equal(builder.hiddenComboRefs.length, 1);
  for (const db of dbs)
    db.prepare(
      "INSERT INTO provider_connections(id,provider,name,auth_type,is_active,created_at,updated_at) VALUES('offline','openai','Offline','apikey',0,datetime('now'),datetime('now'))"
    ).run();
  invalidateDbCache();
  await pair("builder/options");
  for (const preset of ["unknown", "claude", "claude", "cursor", "cursor"])
    await pair("presets", { preset }, preset === "unknown" ? 400 : 200);
  await pair("export");
  console.log(n + " paired combo operations and replace rollback passed");
  const { checkComboTrace } = await import("../../tests/integration/rust-combo-trace.mjs");
  await checkComboTrace({ base, api, cookie, jwt });
}
