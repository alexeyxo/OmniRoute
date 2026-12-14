// Probe the first nonempty chat delta at 1 and 8 clients. k6/http buffers the
// response, so this separate Node client timestamps complete SSE events as read.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";

export const pauseMs = 60;

async function stream(base, cookie, id) {
  const body = JSON.stringify({
    model: "bench/synthetic",
    stream: true,
    messages: [{ role: "user", content: id }],
  });
  const start = performance.now();
  const response = await fetch(base + "/v1/chat/completions", {
    method: "POST",
    headers: { cookie, "content-type": "application/json" },
    redirect: "error",
    signal: AbortSignal.timeout(5000),
    body,
  });
  assert.equal(response.status, 200);
  assert.match(response.headers.get("content-type"), /^text\/event-stream\b/);
  let buffer = "",
    text = "",
    first,
    done;
  for await (const chunk of response.body.pipeThrough(new TextDecoderStream())) {
    const at = performance.now() - start;
    const frames = (buffer + chunk).split(/\r?\n\r?\n/);
    buffer = frames.pop();
    for (const frame of frames) {
      const data = frame
        .split(/\r?\n/)
        .filter((s) => s.startsWith("data:"))
        .map((s) => s.slice(5).trimStart())
        .join("\n");
      if (!data) continue;
      assert.equal(done, undefined, "Data after [DONE]");
      if (data === "[DONE]") {
        done = at;
        continue;
      }
      const delta = JSON.parse(data).choices?.[0]?.delta?.content;
      if (delta) {
        first ??= at;
        text += delta;
      }
    }
  }
  assert.equal(buffer.trim(), "");
  assert.equal(text, "ok-" + id);
  assert.ok(done >= first, "Missing text or [DONE]");
  return { first, done, gap: done - first };
}

export async function firstText(base, cookie, clients) {
  assert.match(base, /^http:\/\/127\.0\.0\.1:\d{1,5}$/);
  const phase = randomUUID().slice(0, 8);
  const samples = [];
  await Promise.all(
    Array.from({ length: clients }, async (_, vu) => {
      for (let i = 0; i < 50; i++)
        samples.push(await stream(base, cookie, phase + "-" + vu + "-" + i));
    })
  );
  const percentile = (field, p) => {
    const sorted = samples.map((s) => s[field]).sort((a, b) => a - b);
    return Number(sorted[Math.ceil(p * sorted.length) - 1].toFixed(3));
  };
  return {
    requests: samples.length,
    pauseMs,
    firstMedianMs: percentile("first", 0.5),
    firstP95Ms: percentile("first", 0.95),
    doneP95Ms: percentile("done", 0.95),
    gapMedianMs: percentile("gap", 0.5),
    early: samples.filter((s) => s.gap >= pauseMs / 2).length,
  };
}
