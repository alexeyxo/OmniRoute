// These use the two temporary, independently authenticated HTTP servers.
import assert from "node:assert/strict";

export async function management({ get, post, put, del, check }) {
  const proxy = "/api/settings/proxy";
  const local = { host: "127.0.0.1", port: 12345, username: "local", password: "fixture" };
  const saved = await put(proxy, { level: "provider", id: "sample", proxy: local });
  for (const v of saved) assert.equal(v.providers.sample.password, "***");
  const cleared = await del(proxy + "?level=provider&id=sample");
  for (const v of cleared) assert.equal(v.providers.sample, undefined);

  const sub = "/api/v1/management/proxy-subscriptions";
  const visible = ({ name, url, enabled }) => ({ name, url, enabled });
  const created = await post(
    sub,
    { name: "fixture", url: "https://example.invalid/list" },
    visible
  );
  const path = (i) => sub + "/" + created[i].id;
  await get(
    (i) => path(i) + "/nodes",
    (v) => v.nodes
  );
  const renamed = await check("PATCH", path, { name: "renamed" }, visible);
  for (const v of renamed) assert.equal(v.name, "renamed");
  await del(path);
  const alias = "/api/models/alias";
  await put(alias, { alias: "tiny", model: "bench/synthetic" });
  assert(
    (await get(alias, (v) => v.aliases.tiny)).every((v) => v.aliases.tiny === "bench/synthetic")
  );
  await del(alias + "?alias=tiny");
  assert(
    (await get(alias, (v) => v.aliases.tiny === undefined)).every(
      (v) => v.aliases.tiny === undefined
    )
  );

  const tokens = "/api/sync/tokens";
  const issued = await post(tokens, { name: "fixture", ttl: "2h" }, (v) => [
    v.syncToken.name,
    v.token.startsWith("osync_"),
  ]);
  for (const v of issued) assert.match(v.token, /^osync_/);
  await check(
    "DELETE",
    (i) => tokens + "/" + issued[i].syncToken.id,
    undefined,
    (v) => [v.syncToken.name, Boolean(v.syncToken.revokedAt)]
  );
  await del("/api/combos/metrics");
  await del("/api/settings/cache-metrics");
  await post("/api/settings/models-dev", { action: "stop" });
}

export async function editor({ get, post, keys, model, messages }) {
  for (const prefix of ["/api/v1/vscode/", "/api/v1/vscode/raw/"]) {
    const path = (i) => prefix + keys[i].key;
    for (const tail of ["", "/models", "/v1/models", "/api/tags"]) {
      await get(
        (i) => path(i) + tail,
        (v) =>
          (v.data || v.models)
            .map((m) => m.id || m.model)
            .filter((id) => id?.startsWith("bench/"))
            .sort()
      );
    }
    for (const tail of ["/chat/completions", "/v1/chat/completions", "/api/chat", "/responses"]) {
      const body =
        tail === "/responses"
          ? { model, input: "local reply", stream: false }
          : { model, messages, stream: false };
      const content = (v) =>
        v.choices?.[0]?.message?.content ?? v.message?.content ?? v.output_text;
      const values = await post((i) => path(i) + tail, body, content);
      for (const v of values) assert.equal(content(v), "fixture");
    }
  }
}
