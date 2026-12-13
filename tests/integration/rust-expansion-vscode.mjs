import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
export default async function vscode({ call, pair, db }) {
  const provision = async (p, b) => {
    const r = await call(p, "POST", b);
    assert.ok(r.ok, p + " " + r.status);
    return r.json();
  };
  const { key: token } = await provision("keys", { name: "vscode-test" });
  assert.ok(token);
  await pair("v1/combos", "OPTIONS", 200);
  await pair("v1/combos", "GET", 200);
  for (const prefix of ["v1/vscode/", "v1/vscode/raw/"]) {
    const route = prefix + "[token]";
    for (const tail of [
      "",
      "/models",
      "/v1/models",
      "/api/version",
      "/api/tags",
      "/combos",
      "/api/show",
      "/api/chat",
      "/chat/completions",
      "/v1/chat/completions",
      "/responses",
    ]) {
      await pair(
        route + tail,
        "OPTIONS",
        /version|tags|show|completions/.test(tail) ? 204 : 200,
        undefined,
        { token }
      );
    }
    await pair(route + "/api/version", "GET", 200, undefined, { token });
    await pair(route + "/api/show", "POST", 400, {}, { token });
    await pair(route + "/combos", "GET", 200, undefined, { token });
    assert.equal((await call(prefix + "invalid/models")).status, 401);
  }
  const combos = "v1/vscode/combos/[token]/[[...slug]]";
  await pair(combos, "OPTIONS", 200, undefined, { token, slug: ["models"] });
  await pair(combos, "GET", 200, undefined, { token, slug: ["api", "version"] });
  await pair(combos, "POST", 400, {}, { token, slug: ["api", "show"] });
  await pair(combos, "POST", 404, {}, { token });
  let last;
  const mock = createServer(async (req, res) => {
    const buf = [];
    for await (const bytes of req) buf.push(bytes);
    last = JSON.parse(Buffer.concat(buf));
    if (last.stream) {
      res.setHeader("content-type", "text/event-stream");
      for (const token of ["po", "ng"]) {
        const chunk = {
          id: "chatcmpl-fixture",
          object: "chat.completion.chunk",
          created: 1234,
          model: "chat",
          choices: [{ index: 0, delta: { content: token }, finish_reason: null }],
        };
        res.write("data: " + JSON.stringify(chunk) + "\n\n");
      }
      res.end("data: [DONE]\n\n");
      return;
    }
    res.setHeader("content-type", "application/json");
    res.end(
      JSON.stringify({
        id: "chatcmpl-fixture",
        object: "chat.completion",
        created: 1234,
        model: "chat",
        choices: [
          { index: 0, message: { role: "assistant", content: "pong" }, finish_reason: "stop" },
        ],
        usage: { prompt_tokens: 2, completion_tokens: 1, total_tokens: 3 },
      })
    );
  });
  mock.listen(0, "127.0.0.1");
  await once(mock, "listening");
  try {
    const { node } = await provision("provider-nodes", {
      name: "VS Code mock",
      prefix: "localtest",
      apiType: "chat",
      baseUrl: "http://127.0.0.1:" + mock.address().port + "/v1",
    });
    db.prepare(
      "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('customModels',?,?)"
    ).run(node.id, JSON.stringify([{ id: "chat" }]));
    await provision("providers", { provider: node.id, name: "Fixture", apiKey: "local-test" });
    const combo = { name: "fixture", models: [{ kind: "model", model: "localtest/chat" }] };
    await provision("combos", combo);
    await (await import("../../src/lib/db/combos.ts")).createCombo(combo);
    await pair("v1/combos", "GET", 200);
    const comboBase = "v1/vscode/combos/" + token;
    for (const suffix of ["", "/models", "/v1/models", "/api/tags"]) {
      const list = await call(comboBase + suffix);
      assert.equal(list.status, 200);
      const data = await list.json();
      const models = data.models ?? data.data;
      assert.ok(models.some((m) => (m.id ?? m.model) === "fixture"));
      assert.ok(!models.some((m) => (m.id ?? m.model) === "localtest/chat"));
      if (data.models) assert.equal(models[0].details.format, "omniroute-combo");
    }
    const comboShow = await call(comboBase + "/api/show", "POST", { model: "fixture" });
    assert.equal(comboShow.status, 200);
    const projection = await comboShow.json();
    assert.equal(projection.model_info["general.architecture"], "combo");
    assert.equal(projection.details.format, "omniroute-combo");
    const { key: limited } = await provision("keys", {
      name: "editor-limited",
      allowedModels: ["elsewhere/*"],
    });
    assert.ok(limited);
    for (const prefix of ["v1/vscode/", "v1/vscode/raw/"]) {
      await pair(prefix + "[token]/combos", "GET", 200, undefined, { token });
      const blocked = await call(prefix + limited + "/chat/completions", "POST", {
        messages: [{ role: "user", content: "blocked" }],
        model: "localtest/chat",
      });
      assert.equal(blocked.status, 403);
      await blocked.arrayBuffer();
      assert.equal(last, undefined);
      const catalog = await call(prefix + limited + "/models");
      assert.equal(catalog.status, 200);
      assert.ok(!(await catalog.json()).data.some((m) => m.id === "localtest/chat"));
    }
    for (const prefix of ["v1/vscode/", "v1/vscode/raw/"]) {
      const path = prefix + token;
      for (const tail of ["", "/models", "/v1/models", "/api/tags", "/combos", "v1/combos"]) {
        const r = await call(tail === "v1/combos" ? tail : path + tail, "GET", undefined, {
          authorization: "Bearer " + token,
        });
        assert.equal(r.status, 200, tail);
        const body = await r.json();
        const item = (body.data || body.models).find((m) =>
          tail.endsWith("combos") ? m.name === "fixture" : (m.id || m.model) === "localtest/chat"
        );
        assert.ok(item, tail);
        if (tail.endsWith("combos")) {
          assert.ok(item.capabilities);
          assert.equal(item.id, undefined);
        } else if (tail !== "/api/tags") {
          assert.equal(!!item.url, !prefix.includes("raw"));
        }
      }
      for (const suffix of ["/chat/completions", "/v1/chat/completions"]) {
        const stream = await call(path + suffix, "POST", {
          messages: [{ role: "user", content: "stream " + prefix + suffix }],
          model: "localtest/chat",
          stream: true,
        });
        assert.equal(stream.status, 200);
        assert.match(stream.headers.get("content-type"), /text\/event-stream/);
        const chunks = (await stream.text()).trim().split(/\r?\n\r?\n/);
        assert.equal(chunks.pop(), "data: [DONE]");
        assert.equal(
          chunks.map((line) => JSON.parse(line.slice(6)).choices[0].delta.content).join(""),
          "pong"
        );
      }
      const show = await call(path + "/api/show", "POST", { name: "localtest/chat" });
      assert.equal(show.status, 200);
      assert.equal((await show.json()).model, "localtest/chat");
      for (const tail of ["/chat/completions", "/v1/chat/completions", "/responses", "/api/chat"]) {
        last = undefined;
        const ping = "ping " + prefix + tail;
        const input =
          tail === "/responses" ? { input: ping } : { messages: [{ role: "user", content: ping }] };
        const r = await call(path + tail, "POST", {
          ...input,
          model: "localtest/chat",
          stream: false,
          activeEditor: "private",
          attachments: [{ path: ".env", content: "sensitive" }],
        });
        assert.equal(r.status, 200, tail + " " + r.status);
        assert.match(await r.text(), /pong/);
        assert.ok(last, tail);
        assert.equal(last.model, "chat");
        assert.doesNotMatch(JSON.stringify(last), /private|sensitive/);
      }
    }
  } finally {
    mock.closeAllConnections();
    mock.close();
  }
}
