import { comparedResponses, paired } from "./rust-evidence.mjs";
// Exercise each runtime against a local identity provider and a fresh signing key.
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { randomBytes, createHash } from "node:crypto";
import { exportJWK, generateKeyPair, SignJWT } from "jose";

export async function checkFederation({
  origin,
  session,
  password,
  setting,
  options,
  cookie,
  checkSession,
  nativeFetch,
  jar,
  jarStore,
  db,
  ref,
}) {
  const sso = await import("../../src/app/api/auth/sso/config/route.ts");
  const login = await import("../../src/app/api/auth/oidc/login/route.ts");
  const callback = await import("../../src/app/api/auth/oidc/callback/route.ts");
  callback.oidcCallbackInternals.getCookieStore = jarStore;
  const url = (path) => origin + "/api/auth/" + path;
  const get = (path, auth = "") =>
    nativeFetch(url(path), { redirect: "manual", headers: { cookie: auth } });
  const patch = (data) => nativeFetch(origin + "/api/settings", options("PATCH", data, session));
  const publicConfig = async () => {
    const res = await get("sso/config");
    assert.equal(res.status, 200, "SSO public configuration");
    const actual = await res.json();
    assert.deepEqual(actual, await (await sso.GET()).json());
    assert.ok(!Object.hasOwn(actual, "graphClientSecret"));
    return actual;
  };
  const touched = new Set();
  const configure = (values) => {
    for (const [key, value] of Object.entries(values)) {
      touched.add(key);
      setting(key, value);
    }
  };
  assert.deepEqual(await publicConfig(), { enabled: false });
  const settingsRoute = await import("../../src/app/api/settings/route.ts");
  for (const store of [db, ref])
    store
      .prepare("INSERT INTO key_groups(id,name,is_active) VALUES(?,?,0)")
      .run("inactive", "Inactive test group");
  const entra = { entraSsoEnabled: true, entraTenantId: "example", entraApiAudience: "api://test" };
  const inference = {
    oidcInferenceEnabled: true,
    oidcInferenceIssuer: "https://id.example",
    oidcInferenceAudience: "inference",
  };
  const invalid = [
    { entraSsoEnabled: true },
    entra,
    { ...entra, entraDefaultKeyGroupId: "inactive" },
    { ...entra, entraGroupMappings: [{ groupId: "external", keyGroupId: "missing" }] },
    { oidcInferenceEnabled: true },
    inference,
    { ...inference, oidcInferenceDefaultKeyGroupId: "missing" },
    { oidcEnabled: true },
  ];
  for (const change of invalid) {
    const body = { ...change, currentPassword: password };
    const ts = await settingsRoute.PATCH(
      new Request(origin + "/api/settings", options("PATCH", body, session))
    );
    const rs = await patch(body);
    assert.equal(ts.status, 400, "TS " + Object.keys(change));
    assert.equal(rs.status, 400, "Rust " + Object.keys(change));
    comparedResponses(ts, rs);
    assert.deepEqual(await rs.json(), await ts.json());
  }
  console.log("Eight paired OIDC and Entra configuration refusals passed");
  for (const store of [db, ref]) store.prepare("DELETE FROM key_groups WHERE id=?").run("inactive");
  configure({
    entraSsoEnabled: true,
    entraTenantId: " tenant ",
    entraApiAudience: "api://test",
    entraClientId: "browser",
    entraAuthorityHost: "http://invalid.example",
    entraGraphClientSecret: randomBytes(16).toString("hex"),
  });
  assert.equal((await publicConfig()).authorityHost, "https://login.microsoftonline.com");
  configure({ entraAuthorityHost: "http://localhost:5566///" });
  assert.equal((await publicConfig()).issuer, "http://localhost:5566/tenant/v2.0");
  const disabled = await get("oidc/login");
  assert.equal(disabled.status, 400);
  assert.deepEqual(
    await disabled.json(),
    await (await login.GET(new Request(url("oidc/login")))).json()
  );
  const missing = await patch({ oidcEnabled: true, currentPassword: password });
  assert.equal(missing.status, 400);
  assert.equal((await missing.json()).error.code, "OIDC_ALLOWED_SUBJECTS_REQUIRED");
  for (const [change, expected] of [
    [{ oidcClientId: "x" }, 400],
    [{ oidcIssuer: origin, currentPassword: "incorrect" }, 401],
    [{ passkeyMode: "on" }, 400],
    [{ entraClientId: "y" }, 400],
  ]) {
    assert.equal((await patch(change)).status, expected);
  }
  const clientSecret = randomBytes(24).toString("hex");
  const client = "local-client";
  const { publicKey, privateKey } = await generateKeyPair("RS256");
  const jwk = { ...(await exportJWK(publicKey)), kid: "test", alg: "RS256", use: "sig" };
  let jwt,
    exchange,
    issuer,
    providerStatus = 200,
    count = 0;
  const server = createServer(async (req, res) => {
    res.setHeader("content-type", "application/json");
    if (req.url === "/.well-known/openid-configuration") {
      res.end(
        JSON.stringify({
          issuer,
          authorization_endpoint: issuer + "/auth",
          token_endpoint: issuer + "/exchange",
          jwks_uri: issuer + "/keys",
        })
      );
    } else if (req.url === "/keys") {
      res.end(JSON.stringify({ keys: [jwk] }));
    } else if (req.url === "/exchange" && req.method === "POST") {
      let body = "";
      for await (const chunk of req) body += chunk;
      exchange = new URLSearchParams(body);
      count++;
      res.statusCode = providerStatus;
      res.end(JSON.stringify({ id_token: jwt }));
    } else {
      res.writeHead(404).end();
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  issuer = "http://127.0.0.1:" + server.address().port;
  try {
    const config = {
      oidcEnabled: true,
      oidcIssuer: issuer + "/",
      oidcClientId: client,
      oidcClientSecret: clientSecret,
      oidcAllowedSubjects: ["member", "verified@example.org"],
      oidcAdmissionClaim: { path: "realm.roles", values: ["admin"] },
    };
    configure(config);
    const saved = await patch({ ...config, currentPassword: password });
    assert.equal(saved.status, 200);
    assert.equal((await saved.json()).oidcClientSecret, "********");
    const stored = db
      .prepare("SELECT value FROM key_value WHERE namespace='settings' AND key='oidcClientSecret'")
      .get().value;
    assert.ok(!stored.includes(clientSecret) && stored.includes("enc:v1:"));
    const imported = await nativeFetch(
      origin + "/api/settings/import-json",
      options(
        "POST",
        {
          settings: {
            oidcClientId: "ignored",
            oidcIssuer: "https://untrusted.invalid",
            oidcEnabled: false,
          },
        },
        session
      )
    );
    assert.equal(imported.status, 200);
    for (const runtime of ["rust", "typescript"]) {
      const rust = runtime === "rust";
      const flow = async (overrides = {}, error = "", mode = "") => {
        jar.clear();
        const start = rust
          ? await get("oidc/login")
          : await login.GET(new Request(url("oidc/login")));
        assert.equal(start.status, 307, runtime + " login");
        const location = new URL(start.headers.get("location"));
        assert.equal(location.origin + location.pathname, issuer + "/auth");
        const q = location.searchParams;
        assert.equal(q.get("client_id"), client);
        assert.equal(q.get("scope"), "openid profile email");
        assert.equal(q.get("code_challenge_method"), "S256");
        assert.equal(q.get("redirect_uri"), url("oidc/callback"));
        for (const k of ["oidc_state", "oidc_pkce_verifier", "oidc_nonce"]) {
          const value = cookie(start, k).slice(k.length + 1);
          assert.ok(value);
          jar.set(k, value);
        }
        assert.equal(q.get("state"), jar.get("oidc_state"));
        assert.equal(q.get("nonce"), jar.get("oidc_nonce"));
        const verifier = jar.get("oidc_pkce_verifier");
        assert.equal(
          q.get("code_challenge"),
          createHash("sha256").update(verifier).digest("base64url")
        );
        const before = count;
        providerStatus = mode === "failure" ? 400 : 200;
        jwt =
          mode === "empty"
            ? undefined
            : await new SignJWT({
                iss: issuer,
                aud: client,
                sub: "member",
                nonce: q.get("nonce"),
                realm: { roles: ["admin"] },
                exp: Math.floor(Date.now() / 1000) + 180,
                ...overrides,
              })
                .setProtectedHeader({ alg: "RS256", kid: "test" })
                .sign(privateKey);
        if (mode === "corrupt") jwt = jwt.split(".").slice(0, 2).join(".") + ".AA";
        const path =
          "oidc/callback?state=" +
          (mode === "state" ? "wrong" : q.get("state")) +
          (mode === "missing" ? "" : "&code=local-code");
        const res = rust
          ? await get(path, [...jar].map(([k, v]) => k + "=" + v).join("; "))
          : await callback.GET(new Request(url(path)));
        assert.equal(res.status, 307);
        assert.equal(
          res.headers.get("location"),
          origin + (error ? "/login?oidc_error=" + error : "/dashboard"),
          runtime + " " + mode + " " + error
        );
        if (mode === "state" || mode === "missing") {
          assert.equal(count, before);
          return;
        }
        assert.equal(count, before + 1);
        assert.ok(
          exchange.get("client_secret") === clientSecret &&
            exchange.get("code_verifier") === verifier
        );
        assert.equal(exchange.get("redirect_uri"), url("oidc/callback"));
        if (rust) assert.equal(cookie(res, "oidc_state"), "oidc_state=");
        const sessionCookie = rust
          ? cookie(res, "auth_token")
          : jar.has("auth_token")
            ? "auth_token=" + jar.get("auth_token")
            : undefined;
        if (error) assert.ok(!sessionCookie);
        else {
          await checkSession(sessionCookie, true);
          if (rust)
            for (const key of ["oidc_nonce", "oidc_pkce_verifier"])
              assert.equal(cookie(res, key), key + "=");
        }
      };
      await flow({}, "missing_code", "missing");
      await flow({}, "invalid_state", "state");
      await flow({}, "token_exchange", "failure");
      await flow({}, "no_id_token", "empty");
      await flow({}, "id_token_invalid", "corrupt");
      for (const claims of [
        { aud: "different" },
        { iss: origin },
        { nonce: "different" },
        { exp: 1 },
      ])
        await flow(claims, "id_token_invalid");
      await flow({ sub: "someone", email: "verified@example.org" }, "subject_not_allowed");
      await flow({ realm: { roles: ["reader"] } }, "role_not_allowed");
      await flow({ realm: { roles: ["admin", 3] } }, "role_not_allowed");
      await flow({ sub: "someone", email: "Verified@example.org", email_verified: true });
      await flow();
    }
    paired("GET", "/api/auth/oidc/login", 307);
    paired("GET", "/api/auth/oidc/callback", 307);
    console.log("SSO discovery and 14 OIDC flows per runtime passed with signed loopback tokens");
  } finally {
    server.closeAllConnections();
    await new Promise((resolve) => server.close(resolve));
    for (const key of touched)
      for (const store of [db, ref])
        store.prepare("DELETE FROM key_value WHERE namespace='settings' AND key=?").run(key);
    jar.clear();
    (await import("../../src/lib/db/readCache.ts")).invalidateDbCache("settings");
  }
}
