// Invoked by rust-dashboard-auth.mjs --webauthn. All credentials live in
// Chromium's disposable CTAP2 authenticator and the two isolated test stores.
import { paired } from "./rust-evidence.mjs";
import assert from "node:assert/strict";
import { chromium } from "@playwright/test";

export async function webAuthn({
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
}) {
  const browser = await chromium.launch({
    channel: process.env.CHROME_CHANNEL || "chrome",
    headless: true,
  });
  try {
    const page = await browser.newPage();
    await page.route("**/*", (route) =>
      route.request().url() === origin + "/webauthn-test"
        ? route.fulfill({
            contentType: "text/html",
            body: "<!doctype html><title>Passkeys</title>",
          })
        : new URL(route.request().url()).origin === origin
          ? route.continue()
          : route.abort()
    );
    await page.goto(origin + "/webauthn-test");
    await page.addScriptTag({
      path: "node_modules/@simplewebauthn/browser/dist/bundle/index.umd.min.js",
    });
    const cdp = await page.context().newCDPSession(page);
    await cdp.send("WebAuthn.enable");
    const { authenticatorId } = await cdp.send("WebAuthn.addVirtualAuthenticator", {
      options: {
        protocol: "ctap2",
        transport: "internal",
        hasResidentKey: true,
        hasUserVerification: true,
        isUserVerified: true,
        automaticPresenceSimulation: true,
      },
    });
    const create = (opts) =>
      page.evaluate(
        (optionsJSON) => globalThis.SimpleWebAuthnBrowser.startRegistration({ optionsJSON }),
        opts
      );
    const sign = (opts) =>
      page.evaluate(
        (optionsJSON) => globalThis.SimpleWebAuthnBrowser.startAuthentication({ optionsJSON }),
        opts
      );
    const challenge = "passkey_challenge";
    const currentPassword = password;
    const start = { currentPassword, name: " Test key\u0001 " };
    const run = async (runtime, path, body, auth = "", status = 200) => {
      const target = "passkey/" + path;
      const res =
        runtime === "rust"
          ? await request(target, "POST", body, auth, { origin })
          : await routes[target].POST(
              new Request(
                origin + "/api/auth/" + target,
                options("POST", body, auth, { origin, host: new URL(origin).host })
              )
            );
      const data = await res.json();
      assert.equal(res.status, status, runtime + " " + path + " " + (data.error?.message ?? ""));
      assert.equal(res.headers.get("cache-control"), "no-store");
      if (runtime === "rust" && path.endsWith("verify"))
        assert.equal(cookie(res, challenge), challenge + "=");
      return { res, data };
    };
    const begin = async (runtime, mode) => {
      const { res, data } = await run(
        runtime,
        mode + "/options",
        mode === "login" ? {} : start,
        mode === "login" ? "" : session
      );
      const ticket =
        runtime === "rust" ? cookie(res, challenge) : challenge + "=" + jar.get(challenge);
      if (runtime === "rust") {
        for (const flag of ["HttpOnly", "SameSite=Strict", "Max-Age=300", "Path=/api/auth/passkey"])
          assert.ok(res.headers.get("set-cookie").includes(flag));
      }
      if (mode === "login") assert.deepEqual(data.allowCredentials, []);
      return { ticket, data };
    };
    const transfer = (from, to, id) => {
      const row = from.prepare("SELECT * FROM passkeys WHERE id=?").get(id);
      assert.match(row.public_key, /^[\w-]+$/);
      const names = Object.keys(row);
      to.prepare(
        "INSERT INTO passkeys(" +
          names.join(",") +
          ") VALUES(" +
          names.map(() => "?").join(",") +
          ")"
      ).run(...Object.values(row));
    };
    const finish = async (runtime, status = 200, alter = (v) => v) => {
      const { ticket, data } = await begin(runtime, "login");
      const assertion = alter(await sign(data));
      const result = await run(runtime, "login/verify", assertion, ticket, status);
      if (runtime === "rust") await run(runtime, "login/verify", assertion, ticket, 400);
      return result;
    };
    const join = (ticket, auth = session) => auth + "; " + ticket;
    const other = cookie(await request("login", "POST", { password }), "auth_token");
    const probe = {
      ...start,
      id: "x",
      rawId: "x",
      type: "public-key",
      response: { attestationObject: "x", clientDataJSON: "x" },
    };
    const bound = await begin("rust", "register");
    await run("rust", "register/verify", probe, join(bound.ticket, other), 400);
    await run("rust", "register/verify", probe, join(bound.ticket), 400);
    const denied = await begin("rust", "register");
    await run(
      "rust",
      "register/verify",
      { ...probe, currentPassword: "wrong" },
      join(denied.ticket),
      401
    );
    setting("passkeyMode", "on");
    for (const issuer of ["typescript", "rust"]) {
      const { ticket, data } = await begin(issuer, "register");
      const registration = await create(data);
      const created = await run(
        issuer,
        "register/verify",
        { ...start, ...registration },
        join(ticket)
      );
      const { id, name } = created.data.passkey;
      assert.equal(name, "Test key");
      assert.equal(id, registration.id);
      assert.equal(created.data.passkey.publicKey, undefined);
      if (issuer === "rust") {
        await run(issuer, "register/verify", { ...start, ...registration }, join(ticket), 400);
        transfer(db, ref, id);
      } else transfer(ref, db, id);
      const state = await (await fetch(origin + "/api/settings/require-login")).json();
      assert.equal(state.passkeyAvailable, true);
      assert.equal(state.passwordLoginAllowed, true);
      assert.ok(!JSON.stringify(state).includes(id));
      const consumer = issuer === "rust" ? "typescript" : "rust";
      const signed = await finish(consumer);
      assert.equal(signed.data.success, true);
      const auth =
        consumer === "rust"
          ? cookie(signed.res, "auth_token")
          : "auth_token=" + jar.get("auth_token");
      await checkSession(auth, true);
      if (issuer === "typescript") {
        const used = db.prepare("SELECT counter,last_used_at FROM passkeys WHERE id=?").get(id);
        assert.ok(used.counter > 0 && Date.parse(used.last_used_at));
        // The challenge must also be bound to its exact origin.
        const foreign = await begin("rust", "login");
        const wrongOrigin = await request(
          "passkey/login/verify",
          "POST",
          {
            id,
            rawId: id,
            type: "public-key",
            response: { clientDataJSON: "x", signature: "x", authenticatorData: "x" },
          },
          foreign.ticket,
          { origin: "https://elsewhere.invalid" }
        );
        assert.equal(wrongOrigin.status, 400);
        assert.equal(
          (await wrongOrigin.json()).error.message,
          "The request origin is not allowed for passkeys."
        );
        await finish("rust", 401, (a) => ({
          ...a,
          response: { ...a.response, signature: "AQID" },
        }));
        assert.equal(
          db.prepare("SELECT counter FROM passkeys WHERE id=?").get(id).counter,
          used.counter
        );
        // A stale counter must be rejected even for a valid signature.
        db.prepare("UPDATE passkeys SET counter=? WHERE id=?").run(used.counter + 100, id);
        await finish("rust", 401);
        db.prepare("UPDATE passkeys SET counter=? WHERE id=?").run(used.counter, id);
        await finish("rust");
        setting("setupComplete", true);
        setting("requireLogin", true);
        await page.goto(origin + "/login");
        const button = page.getByRole("button", { name: /sign in with passkey/i });
        await button.click({ timeout: 8000 });
        await page.waitForURL("**/dashboard", { timeout: 10000 });
        const sessionState = await page.request.get(origin + "/api/settings/require-login");
        assert.equal((await sessionState.json()).authenticated, true);
        console.log("Dashboard passkey button signed in");
        await page.context().clearCookies();
        await page.goto(origin + "/webauthn-test");
        await page.addScriptTag({
          path: "node_modules/@simplewebauthn/browser/dist/bundle/index.umd.min.js",
        });
        await cdp.send("WebAuthn.clearCredentials", { authenticatorId });
        for (const store of [db, ref]) store.exec("DELETE FROM passkeys");
        await checkSession(auth, false);
      } else {
        const { secret } = await (await request("mfa/setup", "POST", { password }, session)).json();
        const code = totp.generateHotpCode(secret, totp.totpCounter());
        const { backupCodes } = await (
          await request("mfa/enable", "POST", { password, secret, code }, session)
        ).json();
        const mfa = await finish("rust");
        assert.deepEqual(mfa.data, { success: false, mfaRequired: true });
        assert.equal(cookie(mfa.res, "auth_token"), undefined);
        const pending = cookie(mfa.res, "omniroute_mfa_pending");
        const verified = await request("mfa/verify", "POST", { code: backupCodes[0] }, pending);
        const verifiedSession = cookie(verified, "auth_token");
        await checkSession(verifiedSession, true);
        assert.equal(
          (await request("mfa/disable", "POST", { password, code: backupCodes[1] }, session))
            .status,
          200
        );
        assert.equal(
          (await request("passkey/credentials/" + id, "DELETE", undefined, session)).status,
          200
        );
        await checkSession(verifiedSession, false);
        ref.exec("DELETE FROM passkeys");
      }
    }
    // Each server registered a real CTAP2 credential which the opposite server verified.
    paired("POST", "/api/auth/passkey/register/verify", 200);
    paired("POST", "/api/auth/passkey/login/verify", 200);
    setting("passkeyMode", "off");
    console.log(
      "WebAuthn passed in Chromium, TypeScript ↔ Rust COSE exchange, replay, MFA and revocation"
    );
  } finally {
    await browser.close();
  }
}
