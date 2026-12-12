import assert from "node:assert/strict";

export async function check({ request, provider, hits }) {
  const route = "/api/provider-models";
  const prefs = "/api/settings/cache-config";
  const original = await request(prefs);
  const model = { provider, modelId: "with-headers" };
  const prompt = {
    model: "test/with-headers",
    messages: [{ role: "user", content: "cache options" }],
    stream: false,
  };
  await request(route, model);
  try {
    await request(
      prefs,
      { semanticCacheEnabled: true, semanticCacheTTL: 30000, semanticCacheMaxSize: 10 },
      true,
      "PUT"
    );
    for (const header of ["first", "second"]) {
      await request(
        route,
        {
          ...model,
          upstreamHeaders: { "X-Local-Model": "base" },
          compatByProtocol: { openai: { upstreamHeaders: { "x-local-model": header } } },
        },
        true,
        "PUT"
      );
      const before = hits();
      for (let i = 0; i < 2; i++) {
        const reply = await request("/v1/chat/completions", prompt);
        assert.equal(reply.choices[0].message.content, header);
      }
      assert.equal(hits() - before, 1, "Each configuration needs a separate cache entry");
    }
  } finally {
    await request(
      route + "?provider=" + provider + "&model=" + model.modelId,
      undefined,
      true,
      "DELETE"
    );
    await request(prefs, original, true, "PUT");
    await request("/api/cache/stats", undefined, true, "DELETE");
  }
}
