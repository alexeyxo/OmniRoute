// Synthetic requests terminate at the loopback server in compare-backends.
export async function inference({
  observations,
  native,
  uploadOK,
  api,
  post,
  group,
  node,
  cookie,
  checks,
  base,
  test,
}) {
  await group("provider batch", async () => {
    const url = "providers/test-batch";
    for (const mode of ["provider", "compatible", "all"]) {
      await post(
        url,
        { mode, providerId: mode === "provider" ? node.id : null },
        {
          mode,
          "summary.total": 1,
          "summary.passed": 1,
          "results.0.connectionName": "Mock",
          "results.0.provider": node.id,
        }
      );
    }
    for (const mode of ["oauth", "free", "apikey"])
      await post(url, { mode }, { mode, results: [] });
    await api("POST", url, { mode: "provider" }, {}, 400);
  });
  const model = "bench/synthetic";
  for (const path of ["responses", "responses/compact"]) {
    const text = path.endsWith("compact") ? "compact" : "regular";
    await post(
      "v1/" + path,
      {
        model,
        temperature: 0.7,
        input: [{ type: "message", role: "user", content: [{ type: "input_text", text }] }],
        stream: false,
      },
      { object: "chat.completion", "choices.0.message.content": "ok-" + text },
      path.endsWith("compact") ? "/api/v1/responses/[...path]" : undefined
    );
  }
  for (const [path, fields] of [
    ["images/generations", { prompt: " " }],
    ["music/generations", { prompt: "" }],
    ["videos/generations", {}],
    ["moderations", { input: [] }],
    ["audio/speech", { input: 42 }],
    ["rerank", { query: "query", documents: [] }],
    ["embeddings", { input: [1, "two"] }],
    ["embeddings", { input: [[]] }],
    ["embeddings", { input: "abc", dimensions: 0 }],
    ["search", { query: "" }],
  ])
    await api("POST", "v1/" + path, { model, ...fields }, {}, 400);
  await group("rerank", async () => {
    await post(
      "v1/rerank",
      { model, query: "one", documents: ["first", "second"], top_n: 1 },
      { "results.0.index": 0 }
    );
  });
  await group("speech", async () => {
    const r = await fetch(base + "/api/v1/audio/speech", {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify({ model, input: "local sample", voice: "test" }),
      signal: AbortSignal.timeout(6000),
    });
    checks.push({
      action: "POST /api/v1/audio/speech",
      status: r.status,
      fields: ["audio", "bytes"],
    });
    test(
      r.ok &&
        r.headers.get("content-type")?.includes("audio") &&
        (await r.text()) === "audio-fixture",
      "audio bytes " + r.status
    );
  });
  await group("transcription", async () => {
    const body = new FormData();
    body.append("model", model);
    body.append("file", new Blob(["synthetic-fixture"], { type: "audio/wav" }), "fixture.wav");
    const r = await fetch(base + "/api/v1/audio/transcriptions", {
      method: "POST",
      headers: { cookie },
      body,
      signal: AbortSignal.timeout(6000),
    });
    observations.audioFileForwarded = uploadOK();
    if (!native && !observations.audioFileForwarded) {
      checks.push({ action: "POST /api/v1/audio/transcriptions", status: r.status, fields: [] });
      test(r.status === 400, "invalid multipart rejected");
      await r.arrayBuffer();
      return;
    }
    checks.push({
      action: "POST /api/v1/audio/transcriptions",
      status: r.status,
      fields: ["text"],
    });
    test(r.ok && (await r.json()).text === "transcript", "transcription " + r.status);
  });
}
