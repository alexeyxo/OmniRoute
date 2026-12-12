// All CLI files, state and provider records in this test are disposable fixtures.
import assert from "node:assert/strict";
import { mkdir, writeFile, readFile, symlink, unlink } from "node:fs/promises";
import { join } from "node:path";

export async function extensions({ request, root, data, cookie, key, connection }) {
  const send = (path, body, method = "POST", authorization = key.key) =>
    fetch(root + path, {
      method,
      headers: {
        cookie,
        authorization: "Bearer " + authorization,
        "content-type": "application/json",
      },
      body: JSON.stringify(body),
    });
  const cloud = async (path, body, method) => {
    const response = await send("/api/cloud/" + path, body, method);
    assert.equal(response.status, 200, path + " " + response.status);
    return response.json();
  };
  assert.equal((await send("/api/cloud/auth", {}, "POST", "invalid")).status, 401);
  const auth = await cloud("auth", {});
  assert.equal(auth.connections.length, 1);
  assert.equal(auth.connections[0].hasApiKey, true);
  assert.ok(!JSON.stringify(auth).includes("upstream-test"));
  await cloud("models/alias", { alias: "native-route", model: "test/synthetic" }, "PUT");
  assert.equal(
    (await cloud("models/alias", undefined, "GET")).aliases["native-route"],
    "test/synthetic"
  );
  assert.deepEqual(await cloud("model/resolve", { alias: "native-route" }), {
    provider: "test",
    model: "synthetic",
    alias: "native-route",
  });
  assert.equal(
    (await send("/api/cloud/models/alias", { alias: "native-route", model: "test/other" }, "PUT"))
      .status,
    400
  );
  assert.equal(
    (
      await send(
        "/api/cloud/credentials/update",
        { provider: "unknown", credentials: { accessToken: "disposable" } },
        "PUT"
      )
    ).status,
    404
  );
  await request("/api/models/alias?alias=native-route", undefined, true, "DELETE");
  assert.equal((await request("/api/sync/initialize", {})).modelSyncInitialized, true);
  assert.equal((await request("/api/sync/initialize")).initialized, true);
  assert.equal(
    (await request("/api/v1/issues/report", { title: "isolated check" })).githubIssueCreated,
    false
  );
  assert.equal((await send("/api/usage/" + connection, undefined, "GET")).status, 400);
  assert.equal((await send("/api/usage/missing", undefined, "GET")).status, 404);
  const social = await request("/api/oauth/kiro/social-authorize?provider=github");
  assert.equal(new URL(social.authUrl).searchParams.get("state"), social.state);
  assert.equal(
    (await send("/api/oauth/kiro/social-exchange", { ...social, code: "invalid", state: "wrong" }))
      .status,
    400
  );
  assert.equal(
    (
      await send("/api/oauth/kiro/social-exchange", {
        ...social,
        code: "invalid",
        provider: "google",
      })
    ).status,
    400
  );
  const vm = "/api/version-manager/";
  const tool = "cliproxyapi";
  assert.equal((await send(vm + "install", { tool, version: "../../bad" })).status, 400);
  assert.equal((await send(vm + "check-update?tool=unknown", undefined, "GET")).status, 400);
  for (const op of ["start", "restart"]) assert.equal((await send(vm + op, { tool })).status, 409);
  assert.equal((await request(vm + "stop", { tool })).success, true);
  const cli = "/api/cli-tools/";
  const options = { model: "test/model", baseUrl: root, apiKey: "fixture-secret" };
  assert.ok((await request(cli + "openclaw/auto-order")).provider.order.includes("test"));
  for (const tool of ["claude", "cline", "droid", "kilo", "openclaw", "codex"]) {
    const path = cli + tool + "-settings";
    const body =
      tool === "claude"
        ? { env: { ANTHROPIC_BASE_URL: root, ANTHROPIC_AUTH_TOKEN: options.apiKey } }
        : options;
    const update = await request(path, body);
    const current = await request(path);
    assert.equal(current.hasOmniRoute, true, tool);
    assert.ok(!JSON.stringify(current).includes(options.apiKey));
    const items = await request(cli + "backups?tool=" + tool);
    assert.ok(items.backups.some((r) => r.id === update.backupId));
    assert.ok(!JSON.stringify(items).includes(options.apiKey));
    if (tool === "codex") {
      const { profileId } = await request(cli + "codex-profiles", { name: "local" });
      const profileRoute = cli + "codex-profiles";
      const profile = async () => (await request(profileRoute)).profiles[0];
      assert.equal((await profile()).id, profileId);
      assert.equal((await profile()).model, options.model);
      assert.equal((await profile()).contextWindow, null);
      for (const contextWindow of [0, -5, 1.1, 100000001, "64", undefined]) {
        assert.equal((await send(profileRoute, { profileId, contextWindow }, "PATCH")).status, 400);
      }
      for (const [id, code] of [
        ["../bad", 400],
        ["missing", 404],
      ]) {
        assert.equal(
          (await send(profileRoute, { profileId: id, contextWindow: 1 }, "PATCH")).status,
          code
        );
      }
      const active = join(data, ".codex/config.toml");
      const before = await readFile(active, "utf8");
      for (const contextWindow of [1, null, 100000000]) {
        assert.deepEqual(await request(profileRoute, { profileId, contextWindow }, true, "PATCH"), {
          success: true,
          contextWindow,
        });
        assert.equal((await profile()).contextWindow, contextWindow);
        assert.equal(await readFile(active, "utf8"), before);
      }
      assert.ok(!JSON.stringify(await profile()).includes(options.apiKey));
      await request(path, { ...body, model: "test/changed" });
      await request(cli + "codex-profiles", { profileId }, true, "PUT");
      assert.match((await request(path)).config, /test\/model/);
      assert.match(await readFile(active, "utf8"), /model_context_window = 100000000/);
      await request(cli + "codex-profiles", { profileId }, true, "DELETE");
    }
    await request(cli + "backups", { tool, backupId: update.backupId });
    assert.equal((await request(path)).hasOmniRoute, false);
    await request(cli + "backups", { tool, backupId: update.backupId }, true, "DELETE");
    await request(path, body);
    await request(path, undefined, true, "DELETE");
    assert.equal((await request(path)).hasOmniRoute, false);
  }
  for (const id of ["opencode", "continue"]) {
    const r = await request(cli + "guide-settings/" + id, options);
    assert.ok((await readFile(r.configPath, "utf8")).includes("test/model"));
  }
  const target = join(data, "other.json");
  await mkdir(join(data, ".claude"), { recursive: true });
  await writeFile(target, "{}");
  await symlink(target, join(data, ".claude/settings.json"));
  assert.equal(
    (await send(cli + "claude-settings", { env: { ANTHROPIC_BASE_URL: root } })).status,
    400
  );
  assert.equal(await readFile(target, "utf8"), "{}");
  await unlink(join(data, ".claude/settings.json"));
  console.log("Extensions integration passed");
}
