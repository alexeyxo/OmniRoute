import { paired as recordPair } from "./rust-evidence.mjs";
import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";
const fish = "v1/providers/[provider]/voices",
  voice = fish + "/[voiceId]";
const eleven = "v1/text-to-speech/[voiceId]";
const routes = [
  ...[
    "music",
    "music/plan",
    "music/stream",
    "music/detailed",
    "music/detailed/stream",
    "sound-generation",
    "speech-to-text",
  ].map((p) => ["v1/" + p, "POST"]),
  [eleven, "POST"],
  ["v1/voices", "GET"],
  [fish, "GET", "POST"],
  [voice, "GET", "PATCH", "DELETE"],
];
const params = { provider: "fishaudio", voiceId: "voice-id_2" };
export default async function media({ call, pair, restart }) {
  for (const [path, ...verbs] of routes) {
    await pair(path, "OPTIONS", 204, undefined, params);
    for (const method of verbs) {
      if (path.includes("music") || path.endsWith("sound-generation")) {
        for (const body of [
          "{",
          {},
          path.includes("music")
            ? { prompt: "melody", music_length_ms: 100 }
            : { text: "rain", duration_seconds: 0.3 },
        ])
          await pair(path, method, 400, body);
      } else if (path === voice || path === fish)
        await pair(path, method, 400, undefined, { ...params, provider: "unknown" });
      else if (path === eleven) await pair(path, method, 400, undefined, { voiceId: "bad.id" });
      else await pair(path, method, 401, undefined, params);
    }
  }
  const seen = [];
  let compared = 0;
  const output = Buffer.from([255, 0, 1, 2, 254]);
  const mock = createServer(async (req, res) => {
    const chunks = [];
    for await (const c of req) chunks.push(c);
    seen.push({
      path: req.url,
      method: req.method,
      headers: req.headers,
      body: Buffer.concat(chunks),
    });
    res.writeHead(req.url.includes("fail") ? 429 : 200, {
      "content-type": "audio/mpeg",
      "request-id": "eleven",
      "x-request-id": "fish",
      "retry-after": "3",
      "set-cookie": "secret",
      "x-private": "hidden",
    });
    res.write(output.subarray(0, 1));
    res.end(output.subarray(1));
  });
  mock.listen(0, "127.0.0.1");
  await once(mock, "listening");
  try {
    const { db, origin } = await restart({ MEDIA_FIXTURE_PORT: String(mock.address().port) });
    const { key } = await (await call("keys", "POST", { name: "audio-test" })).json();
    assert.ok(key);
    const { createProviderConnection } = await import("../../src/lib/db/providers.ts");
    for (const p of ["elevenlabs", "fishaudio"]) {
      await createProviderConnection({
        provider: p,
        name: p,
        authType: "apikey",
        isActive: true,
        apiKey: p + "-fixture",
      });
      db.prepare(
        "INSERT INTO provider_connections(id,provider,name,auth_type,is_active,api_key,created_at,updated_at) VALUES(?,?,?,'apikey',1,?,datetime('now'),datetime('now'))"
      ).run("fixture-" + p, p, p, p + "-fixture");
    }
    for (const [path, ...verbs] of routes)
      for (const method of verbs) {
        const isFish = path.startsWith(fish);
        const url =
          path.replace("[provider]", params.provider).replace("[voiceId]", params.voiceId) +
          "?q=fixture&x=1";
        const multipart = path.endsWith("speech-to-text") || (isFish && method === "POST");
        const type = multipart ? "multipart/form-data; boundary=example" : "application/json";
        const data = path.endsWith("sound-generation")
          ? { text: "rain", loop: true }
          : path.includes("music")
            ? { prompt: "melody", seed: 1 }
            : { text: "hello" };
        const body = !["POST", "PATCH"].includes(method)
          ? undefined
          : multipart
            ? Buffer.concat([
                Buffer.from(
                  '--example\r\nContent-Disposition: form-data; name="file"; filename="a.mp3"\r\n\r\n'
                ),
                output,
                Buffer.from("\r\n--example--\r\n"),
              ])
            : JSON.stringify(data);
        const r = await fetch(origin + "/api/" + url, {
          method,
          headers: {
            authorization: "Bearer " + key,
            "content-type": type,
            accept: "audio/mpeg",
            "x-private": "must not forward",
          },
          body,
        });
        assert.equal(r.status, 200, method + " " + path + " " + r.status);
        assert.deepEqual(Buffer.from(await r.arrayBuffer()), output);
        const upstream = seen.pop();
        const mod = await import("../../src/app/api/" + path + "/route.ts");
        const nativeFetch = globalThis.fetch;
        try {
          globalThis.fetch = async (input, init) => {
            const target = new URL(input instanceof Request ? input.url : input);
            assert.equal(
              target.origin,
              isFish ? "https://api.fish.audio" : "https://api.elevenlabs.io"
            );
            return nativeFetch(
              "http://127.0.0.1:" + mock.address().port + target.pathname + target.search,
              init
            );
          };
          const request = new Request(origin + "/api/" + url, {
            method,
            headers: {
              "content-type": type,
              accept: "audio/mpeg",
              "x-private": "must not forward",
            },
            body,
          });
          const ts = await mod[method](request, { params: Promise.resolve(params) });
          assert.equal(ts.status, r.status, "TS " + method + " " + path + " " + ts.status);
          assert.deepEqual(Buffer.from(await ts.arrayBuffer()), output);
          for (const name of [
            "request-id",
            "x-request-id",
            "content-type",
            "retry-after",
            "access-control-allow-methods",
            "access-control-allow-headers",
          ])
            assert.equal(ts.headers.get(name), r.headers.get(name), name);
          const actual = seen.pop();
          assert.equal(actual.path, upstream.path);
          assert.equal(actual.method, upstream.method);
          if (multipart) assert.deepEqual(actual.body, upstream.body);
          else if (body) assert.deepEqual(JSON.parse(actual.body), JSON.parse(upstream.body));
          recordPair(method, "/api/" + path, r.status);
          compared++;
        } finally {
          globalThis.fetch = nativeFetch;
        }
        assert.equal(upstream.method, method);
        assert.equal(upstream.path, "/" + url.replace("v1/providers/fishaudio/voices", "model"));
        assert.equal(upstream.headers["content-type"], type);
        assert.equal(upstream.headers.accept, "audio/mpeg");
        assert.equal(
          upstream.headers.authorization,
          isFish ? "Bearer fishaudio-fixture" : undefined
        );
        assert.equal(upstream.headers["xi-api-key"], isFish ? undefined : "elevenlabs-fixture");
        assert.equal(upstream.headers["x-private"], undefined);
        if (multipart) assert.deepEqual(upstream.body, body);
        else if (body) assert.deepEqual(JSON.parse(upstream.body), data);
        assert.equal(r.headers.get("set-cookie"), null);
        assert.equal(r.headers.get("x-private"), null);
        assert.equal(r.headers.get("request-id"), isFish ? null : "eleven");
        assert.equal(r.headers.get("x-request-id"), isFish ? "fish" : null);
      }
    assert.equal(compared, 14);
    console.log(compared, "paired successful audio requests");
    assert.equal(
      db.prepare("SELECT COUNT(*) n FROM usage_history WHERE provider='elevenlabs'").get().n,
      8
    );
    const { key: limited } = await (
      await call("keys", "POST", {
        name: "audio-limited",
        allowedConnections: ["fixture-fishaudio"],
      })
    ).json();
    assert.ok(limited);
    const blocked = await call("v1/voices", "GET", undefined, {
      authorization: "Bearer " + limited,
    });
    assert.equal(blocked.status, 403);
    await blocked.arrayBuffer();
    assert.equal(seen.length, 0);
    const response = await call("v1/voices?fail", "GET", undefined, {
      authorization: "Bearer " + key,
    });
    assert.equal(response.status, 429);
    assert.equal(response.headers.get("retry-after"), "3");
    await response.arrayBuffer();
  } finally {
    mock.closeAllConnections();
    mock.close();
  }
}
