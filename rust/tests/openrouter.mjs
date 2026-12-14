import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { randomUUID } from "node:crypto";
import { SignJWT } from "jose";

export async function checkOpenRouter({ base, api, cookie, dbs }) {
  const [db] = dbs;
  const route = await import("../../src/app/api/settings/openrouter-routing/route.ts");
  const { applyOpenRouterRouting } = await import("../../open-sse/services/openRouterRouting.ts");
  const { handleOpenRouterTranscription } =
    await import("../../open-sse/handlers/openrouterTranscription.ts");
  const session = await new SignJWT({ authenticated: true })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("1h")
    .sign(new TextEncoder().encode(process.env.JWT_SECRET));
  const path = "settings/openrouter-routing",
    headers = { cookie, "content-type": "application/json" };
  let pairs = 0,
    probes = 0;
  async function pair(input, status = 200) {
    const method = input === undefined ? "GET" : "PUT",
      body = input === "{" ? "{" : JSON.stringify(input);
    const a = await route[method](
      new Request(base + "/api/" + path, {
        method,
        body,
        headers: { ...headers, cookie: "auth_token=" + session },
      })
    );
    const b = await api(path, { method, headers, body });
    assert.equal(a.status, status, "TS " + method + " " + JSON.stringify(input));
    assert.equal(b.status, status, "Rust " + method + " " + JSON.stringify(input));
    comparedResponses(a, b);
    assert.deepEqual(await b.json(), await a.json());
    pairs++;
  }
  assert.equal((await api(path, { method: "PUT", body: "null" })).status, 401);
  await pair();
  const saved = { zdr: true, quantizations: ["fp8", "bf16", "fp8", "fp4"] };
  await pair(saved);
  for (const input of [
    "{",
    [],
    false,
    { zdr: null },
    { quantizations: ["int5"] },
    { quantizations: [] },
    { unknown: true },
    { allowVideoWithoutZdr: "yes" },
  ])
    await pair(input, 400);
  await pair();
  const captured = [];
  const provider = createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    captured.push({ url: req.url, payload: JSON.parse(Buffer.concat(chunks).toString()) });
    res.writeHead(200, { "content-type": "application/json" });
    res.end(
      JSON.stringify({
        choices: [{ message: { role: "assistant", content: "test" } }],
        text: "ok",
        data: [],
      })
    );
  });
  provider.listen(0, "127.0.0.1");
  await once(provider, "listening");
  const address = "http://127.0.0.1:" + provider.address().port + "/v1";
  const key = randomUUID();
  try {
    db.prepare(
      "INSERT INTO provider_nodes(id,type,name,prefix,base_url,created_at,updated_at) VALUES('openrouter','openai-compatible','OpenRouter','or',?,datetime('now'),datetime('now'))"
    ).run(address);
    db.prepare(
      "INSERT INTO provider_connections(id,provider,name,auth_type,api_key,is_active,created_at,updated_at) VALUES('router-fixture','openrouter','fixture','apikey','placeholder',1,datetime('now'),datetime('now'))"
    ).run();
    db.prepare(
      "INSERT INTO api_keys(id,name,key,created_at) VALUES('router-test','router',?,datetime('now'))"
    ).run(key);
    const client = { authorization: "Bearer " + key };
    const chat = "chat/completions",
      model = "qwen/qwen3-235b-a22b";
    async function probe(extra = {}, endpoint = chat, connectionPreset) {
      const request = {
        model,
        ...(endpoint === chat
          ? { messages: [{ role: "user", content: randomUUID() }] }
          : endpoint === "embeddings"
            ? { input: "sample" }
            : { prompt: "sample" }),
        ...extra,
      };
      const kind = endpoint.startsWith("images")
        ? "image"
        : endpoint.startsWith("videos")
          ? "video"
          : endpoint.startsWith("audio")
            ? "audio"
            : "completion";
      const expected = await applyOpenRouterRouting(
        {
          ...request,
          ...(request.preset === undefined && connectionPreset ? { preset: connectionPreset } : {}),
        },
        kind
      );
      const before = captured.length;
      const response = await fetch(base + "/v1/" + endpoint, {
        method: "POST",
        headers: { ...client, "content-type": "application/json" },
        body: JSON.stringify({ ...request, model: "or/" + request.model }),
      });
      const payload = await response.json();
      assert.equal(
        response.status,
        expected.status ?? 200,
        endpoint + " " + JSON.stringify(payload).slice(0, 155)
      );
      if (expected.error) {
        assert.equal(payload.error.message, expected.error);
        assert.equal(captured.length, before);
      } else {
        assert.equal(captured.length, before + 1);
        const result = captured.at(-1);
        assert.equal(result.url, "/v1/" + endpoint);
        assert.deepEqual(result.payload.provider, expected.body.provider);
        assert.equal(result.payload.preset, expected.body.preset);
        assert.equal(result.payload.model, expected.body.model);
      }
      probes++;
    }
    await probe();
    await probe({ provider: { zdr: false, sort: "latency", quantizations: ["mxfp8", "int4"] } });
    await probe({ provider: { quantizations: ["fp4", "mxfp4", "nvfp4"] } });
    await probe({ provider: { quantizations: ["int8"] } });
    await probe({ provider: { quantizations: [] } });
    await probe({ provider: { zdr: 1 } });
    await probe({ model: "openai/gpt-4o" });
    await probe({ model: "openai/gpt-oss-120b" });
    await probe({ model: "openai/gpt-4o", models: [model] });
    await probe({ model: "openai/text-embedding-3-small" }, "embeddings");
    await probe({}, "images/generations");
    await probe({}, "videos/generations");
    db.prepare(
      "UPDATE provider_connections SET provider_specific_data=? WHERE id='router-fixture'"
    ).run(JSON.stringify({ preset: " team " }));
    await probe({ model: "openai/gpt-4o" }, chat, "team");
    await probe({ preset: "client" }, chat, "team");
    await pair({ ...saved, allowImageWithoutZdr: true, allowVideoWithoutZdr: true });
    await probe({}, "images/generations");
    await probe({}, "videos/generations");
    await probe({ input: "test", voice: "fixture", provider: { zdr: false } }, "audio/speech");
    await probe({ provider: { zdr: true } }, "images/generations");
    await probe({ provider: { zdr: true } }, "videos/generations");
    const form = new FormData();
    const file = new File([Uint8Array.from([0, 255, 13, 10, 2])], "speech.opus", {
      type: "audio/opus",
    });
    form.set("file", file);
    form.set("model", "or/openai/whisper-1");
    form.set("language", "ru");
    form.set("temperature", "0.25fixture");
    form.set("provider", JSON.stringify({ zdr: false, sort: "latency" }));
    for (const v of ["word", "segment"]) form.append("timestamp_granularities[]", v);
    const transcription = () =>
      fetch(base + "/v1/audio/transcriptions", { method: "POST", headers: client, body: form });
    const target = {
      baseUrl: address + "/audio/transcriptions",
      authType: "bearer",
      id: "openrouter",
    };
    const reference = await handleOpenRouterTranscription(
      target,
      file,
      "openai/whisper-1",
      "placeholder",
      form
    );
    assert.equal(reference.status, 200);
    const expected = captured.at(-1);
    const audioBefore = captured.length;
    const actual = await transcription();
    assert.equal(actual.status, 200, (await actual.text()).slice(0, 132));
    assert.equal(captured.length, audioBefore + 1);
    assert.deepEqual(captured.at(-1), expected);
    const before = captured.length;
    form.set("provider", "{");
    assert.equal((await transcription()).status, 400);
    assert.equal(captured.length, before);
    await pair(null);
    await pair();
    await probe({ provider: { zdr: true } }, chat, "team");
    db.prepare(
      "UPDATE key_value SET value=? WHERE namespace='settings' AND key='openRouterRouting'"
    ).run('{"zdr":123}');
    assert.equal((await api(path, { headers })).status, 503);
    const unavailableBefore = captured.length;
    const res = await fetch(base + "/v1/" + chat, {
      method: "POST",
      headers: { ...client, "content-type": "application/json" },
      body: JSON.stringify({
        model: "or/" + model,
        messages: [{ role: "user", content: "bad policy" }],
      }),
    });
    assert.equal(res.status, 503);
    assert.equal(captured.length, unavailableBefore);
    await pair(null);
    console.log(
      pairs +
        " paired OpenRouter settings responses, " +
        probes +
        " policy decisions, transcription and corrupt-policy checks passed"
    );
  } finally {
    provider.closeAllConnections();
    provider.close();
    db.exec(
      "DELETE FROM provider_connections WHERE id='router-fixture'; DELETE FROM provider_nodes WHERE id='openrouter'; DELETE FROM api_keys WHERE id='router-test'"
    );
  }
}
