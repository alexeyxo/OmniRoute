import { paired as recordPair } from "./rust-evidence.mjs";
// Drive both sets of handlers using independent disposable stores. OTP seeds,
// recovery codes, sessions and signing keys are generated here and never printed.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { randomBytes } from "node:crypto";
import { mkdtemp, mkdir, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { SignJWT } from "jose";
import "tsx/esm";
const nativeFetch = globalThis.fetch;
const home = await mkdtemp(join(tmpdir(), "omni-auth-"));
const password = randomBytes(20).toString("hex");
const data = join(home, "rust");
const reference = join(home, "reference");
const env = {
  PATH: process.env.PATH,
  HOME: home,
  DATA_DIR: data,
  INITIAL_PASSWORD: password,
  JWT_SECRET: randomBytes(32).toString("hex"),
  STORAGE_ENCRYPTION_KEY: randomBytes(32).toString("hex"),
  ARENA_ELO_SYNC_ENABLED: "false",
  OPENROUTER_PROVIDER_STATS_ENABLED: "false",
  DISABLE_SQLITE_AUTO_BACKUP: "true",
  OMNIROUTE_DISABLE_MFA: "false",
  PASSKEY_MODE_OVERRIDE: "",
  API_PORT: "0",
};
let server, exit, origin, db, ref;
async function stop() {
  db?.close();
  db = undefined;
  if (server && server.exitCode === null && server.signalCode === null) {
    server.kill();
    await exit;
  }
}
async function start(vars = {}) {
  await stop();
  server = spawn("target/debug/omniroute", ["--server"], {
    env: { ...env, ...vars },
    stdio: ["ignore", "pipe", "inherit"],
  });
  exit = once(server, "exit");
  const [msg] = await Promise.race([
    once(server.stdout, "data"),
    exit.then(() => {
      throw Error("server exited");
    }),
  ]);
  origin = new URL(msg.toString().split(" ")[1]).origin;
  db = new DatabaseSync(join(data, "storage.sqlite"));
  db.exec("PRAGMA busy_timeout=5000");
}
const key = new TextEncoder().encode(env.JWT_SECRET);
const pendingName = "omniroute_mfa_pending";
const cookie = (r, name) =>
  r.headers
    .getSetCookie()
    .find((s) => s.startsWith(name + "="))
    ?.split(";")[0];
const token = (c) => c?.slice(c.indexOf("=") + 1);
const pathOf = (path) => origin + "/api/auth/" + path;
function options(method, body, cookie = "", extra = {}) {
  return {
    method,
    headers: { cookie, "content-type": "application/json", ...extra },
    body: typeof body === "string" ? body : JSON.stringify(body),
  };
}
const request = (path, method = "GET", body, auth, extra) =>
  nativeFetch(pathOf(path), options(method, body, auth, extra));
const login = (extra) => request("login", "POST", { password }, "", extra);
const verify = (auth, code) => request("mfa/verify", "POST", { code }, auth);
const checkSession = async (auth, expected) =>
  assert.deepEqual(await (await request("status", "GET", undefined, auth)).json(), {
    authenticated: expected,
  });
let pairs = 0;
try {
  await mkdir(reference);
  await start();
  Object.assign(process.env, env, { DATA_DIR: reference });
  const { getDbInstance } = await import("../../src/lib/db/core.ts");
  const { invalidateDbCache } = await import("../../src/lib/db/readCache.ts");
  const tags = await import("../../src/shared/utils/dashboardSessionToken.ts");
  const totp = await import("../../src/lib/auth/totp.ts");
  const { decrypt } = await import("../../src/lib/db/encryption.ts");
  const { resetLoginGuardForTests } = await import("../../src/server/auth/loginGuard.ts");
  const routes = {
    login: await import("../../src/app/api/auth/login/route.ts"),
    "mfa/status": await import("../../src/app/api/auth/mfa/status/route.ts"),
    "mfa/setup": await import("../../src/app/api/auth/mfa/setup/route.ts"),
    "mfa/enable": await import("../../src/app/api/auth/mfa/enable/route.ts"),
    "mfa/disable": await import("../../src/app/api/auth/mfa/disable/route.ts"),
    "mfa/verify": await import("../../src/app/api/auth/mfa/verify/route.ts"),
    "passkey/register/options":
      await import("../../src/app/api/auth/passkey/register/options/route.ts"),
    "passkey/register/verify":
      await import("../../src/app/api/auth/passkey/register/verify/route.ts"),
    "passkey/login/options": await import("../../src/app/api/auth/passkey/login/options/route.ts"),
    "passkey/login/verify": await import("../../src/app/api/auth/passkey/login/verify/route.ts"),
    "passkey/credentials": await import("../../src/app/api/auth/passkey/credentials/route.ts"),
    item: await import("../../src/app/api/auth/passkey/credentials/[id]/route.ts"),
  };
  ref = getDbInstance();
  const jar = new Map();
  const jarStore = async () => ({
    get: (name) => (jar.has(name) ? { value: jar.get(name) } : undefined),
    set: (name, value, opts) => (opts.maxAge === 0 ? jar.delete(name) : jar.set(name, value)),
    delete: (name) => jar.delete(name),
  });
  routes.login.authRouteInternals.getCookieStore = jarStore;
  routes["mfa/verify"].mfaVerifyRouteInternals.getCookieStore = jarStore;
  (await import("../../src/lib/auth/passkeyHttp.ts")).passkeyRouteInternals.getCookieStore =
    jarStore;
  const first = await login();
  assert.equal(first.status, 200);
  const session = cookie(first, "auth_token");
  assert.ok((await tags.verifyDashboardSessionToken(token(session), key))?.jti);
  const both = (sql, ...params) => {
    for (const store of [ref, db]) store.prepare(sql).run(...params);
  };
  function setting(name, v) {
    both(
      "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('settings',?,?)",
      name,
      JSON.stringify(v)
    );
    invalidateDbCache("settings");
  }
  const { checkAccess } = await import("./rust-access.mjs");
  await checkAccess({ origin, password, session, nativeFetch, db, ref, both, setting, options });
  const readState = () =>
    JSON.parse(
      db.prepare("SELECT value FROM key_value WHERE namespace='dashboardMfa' AND key='state'").get()
        ?.value ?? "null"
    );
  async function pair(path, method = "GET", body, status = 200, auth = session) {
    const item = path.startsWith("passkey/credentials/");
    const id = path.split("/").at(-1);
    const ceremony = /^passkey\/(login|register)\//.test(path);
    const extra = ceremony ? { origin, host: new URL(origin).host } : {};
    const headers = options(method, body, auth, extra);
    const ts = await routes[item ? "item" : path][method](new Request(pathOf(path), headers), {
      params: Promise.resolve({ id }),
    });
    const rs = await request(path, method, body, auth, ceremony ? { origin } : {});
    const title = method + " " + path;
    assert.equal(ts.status, status, title + " TS");
    assert.equal(rs.status, status, title + " Rust");
    const [left, right] = await Promise.all([rs.json(), ts.json()]);
    if (ts.headers.get("cache-control") === "no-store")
      assert.equal(rs.headers.get("cache-control"), "no-store", title);
    for (const v of [left, right]) {
      if (ceremony && status === 200 && path.endsWith("/options")) {
        assert.match(v.challenge, /^[a-zA-Z0-9_-]{43}$/);
        v.challenge = true;
      }
      if (v.requestId) {
        assert.match(v.requestId, /^[a-f0-9-]{36}$/);
        delete v.requestId;
      }
      if (ceremony && status === 429) {
        const expected = Number((v === left ? rs : ts).headers.get("retry-after"));
        assert.ok(expected > 0 && expected <= 900);
        assert.equal(v.error.retry_after, expected);
        assert.ok(Math.abs(Date.parse(v.error.reset_at) - Date.now() - expected * 1000) < 5000);
        delete v.error.reset_at;
      }
      if (v.enabledAt) {
        assert.ok(Number.isFinite(Date.parse(v.enabledAt)));
        v.enabledAt = true;
      }
    }
    if (path === "mfa/setup" && status === 200) {
      for (const v of [left, right]) {
        assert.ok(/^[A-Z2-7]{32}$/.test(v.secret));
        assert.ok(v.otpauthUri === totp.buildOtpAuthUri({ secret: v.secret, account: "admin" }));
        assert.ok(v.qrCodeDataUri.startsWith("data:image/png;base64,"));
        const png = Buffer.from(v.qrCodeDataUri.split(",")[1], "base64");
        assert.equal(png.readUInt32BE(16), 240);
        assert.equal(png.readUInt32BE(20), 240);
      }
    } else if (path === "mfa/enable" && status === 200) {
      for (const v of [left, right]) {
        assert.equal(v.success, true);
        assert.equal(new Set(v.backupCodes).size, 10);
        assert.ok(
          v.backupCodes.every((c) => /^[A-HJKMNP-TV-Z2-9]{5}-[A-HJKMNP-TV-Z2-9]{5}$/.test(c))
        );
      }
    } else assert.deepEqual(left, right, title);
    recordPair(method, "/api/auth/" + (item ? "passkey/credentials/[id]" : path), status);
    pairs++;
    return { rs, data: left };
  }

  const register = "passkey/register/options";
  const discover = "passkey/login/options";
  await pair(register, "POST", {}, 401, "");
  await pair(register, "POST", {}, 400);
  await pair(discover, "POST", "{", 400, "");
  await pair(discover, "POST", {}, 400, ""); // IP origins are not WebAuthn domains
  origin = origin.replace("127.0.0.1", "localhost");
  await pair(discover, "POST", {}, 404, "");
  await pair("passkey/register/verify", "POST", {}, 400);
  await pair("passkey/login/verify", "POST", {}, 400, "");
  await pair(register, "POST", { currentPassword: "wrong" }, 401);
  await pair(register, "POST", { currentPassword: password });
  if (process.argv.includes("--webauthn")) {
    const { webAuthn } = await import("./rust-webauthn.mjs");
    await webAuthn({
      origin,
      session,
      password,
      db,
      ref,
      jar,
      routes,
      request,
      setting,
      options,
      cookie,
      checkSession,
      totp,
    });
  }
  origin = origin.replace("localhost", "127.0.0.1");

  const { checkFederation } = await import("./rust-oidc.mjs");
  await checkFederation({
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
  });
  // A failed sign-out must not claim that copies of the session are revoked.
  db.exec(`CREATE TRIGGER block_revocation BEFORE INSERT ON key_value
    WHEN NEW.namespace='settings' AND NEW.key='revokedDashboardSessions'
    BEGIN SELECT RAISE(ABORT,'synthetic failure'); END`);
  const rejected = await request("logout", "POST", {}, session);
  assert.equal(rejected.status, 503);
  assert.equal(rejected.headers.get("retry-after"), "1");
  assert.equal(rejected.headers.get("set-cookie"), null);
  db.exec("DROP TRIGGER block_revocation");
  await checkSession(session, true);
  db.exec(
    "INSERT INTO memories(id,api_key_id,type,content,created_at) VALUES ('restore-test','test','factual','indextest',datetime('now'))"
  );
  const matches = () =>
    db.prepare("SELECT count(*) n FROM memory_fts WHERE memory_fts MATCH 'indextest'").get().n;
  assert.equal(matches(), 1);
  const snapshot = await nativeFetch(origin + "/api/db-backups/export", {
    headers: { cookie: session },
  });
  assert.equal(snapshot.status, 200);
  const sqlite = await snapshot.arrayBuffer();
  db.exec("DELETE FROM memories WHERE id='restore-test'");
  assert.equal(matches(), 0);
  db.exec("CREATE VIRTUAL TABLE other_fts USING fts5(content)");
  const other = await nativeFetch(origin + "/api/db-backups/export", {
    headers: { cookie: session },
  });
  assert.equal(other.status, 200);
  const unsupported = await other.arrayBuffer();
  db.exec("DROP TABLE other_fts");
  const refused = await nativeFetch(origin + "/api/db-backups/import", {
    method: "POST",
    headers: { cookie: session, "content-type": "application/octet-stream" },
    body: unsupported,
  });
  assert.equal(refused.status, 400);
  assert.equal(matches(), 0);
  const disposable = cookie(await login(), "auth_token");
  const signedOut = await request("logout", "POST", {}, disposable);
  assert.equal(signedOut.status, 200);
  const oldState = await request("status", "GET", undefined, disposable);
  const update = await nativeFetch(
    origin + "/api/settings",
    options(
      "PATCH",
      { currentPassword: password, passkeyMode: "only", mfaSecret: "ignored", mfaEnabled: true },
      session
    )
  );
  assert.deepEqual([(await oldState.json()).authenticated, update.status], [false, 409]);
  const patch = await nativeFetch(
    origin + "/api/settings",
    options("PATCH", { mfaSecret: "ignored", mfaEnabled: true }, session)
  );
  assert.equal(patch.status, 200);
  assert.ok(!Object.hasOwn(await patch.json(), "mfaSecret"));
  const imported = await nativeFetch(
    origin + "/api/settings/import-json",
    options(
      "POST",
      {
        settings: { revokedDashboardSessions: [], sessionsValidAfter: 0, passkeyMode: "only" },
      },
      session
    )
  );
  assert.equal(imported.status, 200);
  await checkSession(disposable, false);
  const exported = await nativeFetch(origin + "/api/settings/export-json", {
    headers: { cookie: session },
  });
  assert.ok(!Object.hasOwn((await exported.json()).settings, "revokedDashboardSessions"));
  await pair("mfa/status", "GET", undefined, 401, "");
  await pair("mfa/status");
  await pair("mfa/setup", "POST", "{", 400);
  await pair("mfa/setup", "POST", {}, 400);
  await pair("mfa/enable", "POST", { secret: "wrong", code: " ", password: false }, 400);
  await pair("mfa/disable", "POST", { password }, 409);
  await pair("mfa/verify", "POST", { code: "000000" }, 401, "");
  await pair("mfa/setup", "POST", { password: "wrong" }, 401);
  const { secret } = (await pair("mfa/setup", "POST", { password })).data;
  assert.equal(readState(), null);
  const current = () => totp.generateHotpCode(secret, totp.totpCounter());
  await pair("mfa/enable", "POST", { password, secret, code: "invalid" }, 401);
  const { backupCodes } = (await pair("mfa/enable", "POST", { password, secret, code: current() }))
    .data;
  const state = readState();
  assert.ok(state.secret.startsWith("enc:v1:") && decrypt(state.secret) === secret);
  assert.equal(state.lastTotpCounter, null);
  const restoreDb = await nativeFetch(origin + "/api/db-backups/import", {
    method: "POST",
    headers: { cookie: session, "content-type": "application/octet-stream" },
    body: sqlite,
  });
  assert.equal(restoreDb.status, 200);
  assert.equal(matches(), 1);
  await checkSession(disposable, false);
  assert.ok(readState()?.secret === state.secret);
  assert.ok(state.backupCodeHashes.every((hash) => hash.startsWith("$2")));
  assert.ok(!backupCodes.some((code) => JSON.stringify(state).includes(code)));
  // Feed the Rust-encrypted record to TypeScript to check cross-runtime use.
  ref
    .prepare("UPDATE key_value SET value=? WHERE namespace='dashboardMfa' AND key='state'")
    .run(JSON.stringify(state));
  await pair("mfa/status");
  await pair("mfa/setup", "POST", { password }, 409);
  await pair("mfa/enable", "POST", { password, secret, code: current() }, 409);
  await pair("mfa/disable", "POST", { password }, 400);
  await start();
  await checkSession(disposable, false);
  await pair("mfa/status");
  const challenged = await pair("login", "POST", { password }, 200, "");
  assert.deepEqual(challenged.data, { success: false, mfaRequired: true });
  assert.equal(cookie(challenged.rs, "auth_token"), undefined);
  const pending = cookie(challenged.rs, pendingName);
  const flags = challenged.rs.headers.get("set-cookie");
  for (const flag of ["HttpOnly", "SameSite=Strict", "Max-Age=300", "Path=/api/auth/mfa"])
    assert.ok(flags.includes(flag));
  assert.ok(await tags.verifyMfaPendingToken(token(pending), key));
  await checkSession("auth_token=" + token(pending), false);
  await checkSession(pending, false);
  const expired = await new SignJWT({ mfaPending: true })
    .setAudience("omniroute:dashboard-mfa-pending")
    .setProtectedHeader({ alg: "HS256" })
    .setIssuedAt()
    .setExpirationTime(Math.floor(Date.now() / 1000) - 60)
    .sign(key);
  const timedOut = await verify(pendingName + "=" + expired, current());
  assert.equal(timedOut.status, 401);
  assert.equal((await timedOut.json()).mfaExpired, true);
  assert.equal(readState().lastTotpCounter, null);
  const tsPending = pendingName + "=" + jar.get(pendingName);
  jar.set(pendingName, token(pending));
  await pair("mfa/verify", "POST", { code: "wrong" }, 401, tsPending);
  const value = current();
  const accepted = await pair("mfa/verify", "POST", { code: value }, 200, tsPending);
  assert.equal(accepted.data.method, "totp");
  assert.equal(cookie(accepted.rs, pendingName), pendingName + "=");
  await checkSession(cookie(accepted.rs, "auth_token"), true);
  await checkSession("auth_token=" + jar.get("auth_token"), true);
  jar.set(pendingName, token(pending));
  await pair("mfa/verify", "POST", { code: value }, 401, tsPending);
  const restore = backupCodes[0].replace("-", " ").toLowerCase();
  const recovered = await pair("mfa/verify", "POST", { code: restore }, 200, pending);
  assert.deepEqual(recovered.data, {
    success: true,
    method: "backup_code",
    backupCodesRemaining: 9,
  });
  jar.set(pendingName, token(pending));
  await pair("mfa/verify", "POST", { code: restore }, 401, pending);
  const raced = await Promise.all([
    verify(pending, backupCodes[1]),
    verify(pending, backupCodes[1]),
  ]);
  assert.deepEqual(raced.map((r) => r.status).sort(), [200, 401]);
  assert.equal(readState().backupCodeHashes.length, 8);
  const connectCli = (totp) =>
    nativeFetch(origin + "/api/cli/connect", options("POST", { password, totp }));
  const requiredCli = await connectCli();
  assert.equal(requiredCli.status, 401);
  assert.equal((await requiredCli.json()).mfaRequired, true);
  const concurrent = await Promise.all([connectCli(backupCodes[3]), connectCli(backupCodes[3])]);
  assert.deepEqual(concurrent.map((r) => r.status).sort(), [200, 401]);
  assert.equal(readState().backupCodeHashes.length, 7);
  const connected = await concurrent.find((r) => r.ok).json();
  assert.equal(connected.scope, "admin");
  assert.ok(connected.token.startsWith("oma_live_"));
  assert.ok(
    db
      .prepare(
        "SELECT COUNT(*) AS n FROM audit_log WHERE action='cli.connect.success' AND target='cli-access-token'"
      )
      .get().n >= 1
  );
  const pairedAuth = await nativeFetch(origin + "/api/cli/whoami", {
    headers: { authorization: "Bearer " + connected.token },
  });
  assert.equal((await pairedAuth.json()).id, connected.id);
  await pair("mfa/disable", "POST", { password, code: backupCodes[2] });
  await pair("mfa/status");
  assert.equal(readState(), null);
  await pair("mfa/verify", "POST", { code: "123456" }, 401, pending);
  await checkSession(cookie(await login(), "auth_token"), true);

  const collection = "passkey/credentials";
  await pair(collection, "GET", undefined, 401, "");
  await pair(collection);
  await pair(collection + "/bad!", "DELETE", undefined, 400);
  await pair(collection + "/missing", "PATCH", { name: "x" }, 404);
  await pair(collection + "/missing", "DELETE", undefined, 404);
  setting("passkeyMode", "only");
  for (const [id, rp] of [
    ["local", "localhost"],
    ["first", "example.org"],
    ["other", "example.org"],
  ]) {
    both(
      "INSERT INTO passkeys(id,name,public_key,rp_id,device_type,created_at,backed_up) VALUES(?,?,'AQID',?,'multiDevice',?,1)",
      id,
      id,
      rp,
      new Date().toISOString()
    );
  }
  await pair(collection);
  await pair(collection + "/local", "PATCH", { name: "  \u0001Screen key  " });
  await pair(collection + "/local", "PATCH", { name: "   " });
  await pair(collection + "/local", "PATCH", { name: "x".repeat(65) }, 400);
  await pair(collection + "/local", "PATCH", "{", 400);
  await pair(collection + "/local", "DELETE");
  const passkeySession =
    "auth_token=" + (await tags.mintDashboardSessionToken(key, { passkeyId: "first" }));
  await checkSession(passkeySession, true);
  await pair(collection + "/first", "DELETE");
  await checkSession(passkeySession, false);
  await pair(collection + "/other", "DELETE", undefined, 409);
  const remotePairing = await nativeFetch(
    origin + "/api/cli/connect",
    options("POST", { password }, "", { "x-forwarded-for": "192.0.2.1" })
  );
  assert.equal(remotePairing.status, 403);
  assert.equal((await remotePairing.json()).passkeyOnly, true);
  assert.equal((await login({ "x-forwarded-for": "192.0.2.1" })).status, 403);
  setting("passkeyMode", "on");
  origin = origin.replace("127.0.0.1", "localhost");
  await pair(discover, "POST", {}, 200, "");
  origin = origin.replace("localhost", "127.0.0.1");
  await pair(collection + "/other", "DELETE");
  await pair(collection);
  const revoked = await new SignJWT({ authenticated: true })
    .setJti("old")
    .setIssuedAt()
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("5m")
    .sign(key);
  setting("revokedDashboardSessions", [{ jti: "old", exp: Math.floor(Date.now() / 1000) + 300 }]);
  await checkSession("auth_token=" + revoked, false);
  await pair(collection, "GET", undefined, 401, "auth_token=" + revoked);

  resetLoginGuardForTests();
  await start();
  origin = origin.replace("127.0.0.1", "localhost");
  for (let i = 0; i < 5; i++)
    await pair(register, "POST", { currentPassword: "wrong" }, i === 4 ? 429 : 401);
  await pair(register, "POST", { currentPassword: password }, 429);
  // The lockout budget is shared across login, verification and enrollment.
  resetLoginGuardForTests();
  await start();
  both(
    "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('dashboardMfa','state',?)",
    JSON.stringify(state)
  );
  const challenge = cookie(await login(), pendingName);
  const protectedHeaders = (await login({ "x-forwarded-proto": "https" })).headers.get(
    "set-cookie"
  );
  assert.ok(protectedHeaders.includes("Secure"));
  for (let i = 0; i < 4; i++) assert.equal((await verify(challenge, "bad-" + i)).status, 401);
  const locked = await request("login", "POST", { password: "wrong" });
  assert.equal(locked.status, 429);
  assert.ok(Number(locked.headers.get("retry-after")) > 0);
  assert.equal((await login()).status, 429);
  assert.equal((await connectCli()).status, 429);
  assert.equal((await verify(challenge, current())).status, 429);
  await start({ OMNIROUTE_DISABLE_MFA: "true" });
  const remote = await login({ "x-forwarded-for": "192.0.2.1" });
  assert.equal((await remote.json()).mfaRequired, true);
  assert.equal(
    (
      await request("mfa/disable", "POST", { password }, session, {
        "x-forwarded-for": "127.0.0.1",
      })
    ).status,
    400
  );
  const local = await login();
  assert.ok(cookie(local, "auth_token"));
  assert.equal((await request("mfa/disable", "POST", { password }, session)).status, 200);
  assert.equal(readState(), null);
  assert.ok(
    db.prepare("SELECT count(*) AS n FROM audit_log WHERE action='auth.mfa.disabled'").get().n >= 2
  );
  await start();
  db.exec(
    "INSERT INTO key_value(namespace,key,value) VALUES('dashboardMfa','state','broken-json')"
  );
  const corrupted = await login();
  assert.equal((await corrupted.json()).mfaRequired, true);
  assert.equal(cookie(corrupted, "auth_token"), undefined);
  const invalid = await verify(cookie(corrupted, pendingName), "123456");
  assert.equal(invalid.status, 401);
  console.log(
    "Dashboard auth passed",
    pairs,
    "paired requests, restart, session revocation, replay, concurrent recovery and shared lockout checks"
  );
} finally {
  await stop();
  ref?.close();
  await rm(home, { recursive: true, force: true });
}
