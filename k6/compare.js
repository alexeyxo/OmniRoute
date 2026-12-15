// Локальный REST-тест OmniRoute. По выбору пользователя сравниваем чат, SSE и
// настройки с 1 и 8 клиентами. Для проверки устойчивости смешиваем эти операции
// поровну при 32–128 клиентах. В длительном тесте пауза между запросами 200 мс.
import http from "k6/http";
import execution from "k6/execution";
import { check, fail, sleep } from "k6";
import { Trend, Counter } from "k6/metrics";
const { BASE, COOKIE, CASE } = __ENV;
// Each VU owns a separate conversation and resends the accumulated turns.
let transcript = [];
let conversation = "";
if (!/^http:\/\/127\.0\.0\.1:\d+$/.test(BASE)) throw Error("Local servers only");
const elapsed = new Trend("verified_ms", true),
  bytes = new Counter("verified_bytes");
const vus = Number(__ENV.CLIENTS),
  count = Number(__ENV.COUNT);
const mode = __ENV.MODE || "load";
const operations = ["chat", "sse", "settings"];
const mixed = CASE === "mixed";
const timings = mixed ? operations.map((key) => new Trend("latency_" + key, true)) : [];
const counts = mixed ? operations.map((key) => new Counter("requests_" + key)) : [];
// Six consecutive 20s load windows give each implementation a two-minute profile.
// The fixed-rate control offers the same traffic to both builds. Keep a
// bounded pool and let the Node harness reject any dropped iterations.
const fixedRate = {
  executor: "constant-arrival-rate",
  rate: 1500,
  timeUnit: "1s",
  preAllocatedVUs: vus,
  maxVUs: vus,
};
const scenarios = {
  "fixed-pilot": { ...fixedRate, duration: "5s" },
  "fixed-rate": { ...fixedRate, duration: "10s" },
  smoke: { executor: "shared-iterations", iterations: count, vus, maxDuration: "30s" },
  concurrency: { executor: "constant-vus", vus, duration: "10s" },
  chat: { executor: "constant-vus", vus, duration: "10s" },
  load: { executor: "constant-vus", vus, duration: "20s" },
  pilot: { executor: "constant-vus", vus, duration: "5s" },
  retention: { executor: "constant-vus", vus, duration: "20s" },
  "overnight-pilot": { executor: "constant-vus", vus, duration: "5s" },
  endurance: { executor: "constant-vus", vus, duration: "1m" },
  capacity: { executor: "constant-vus", vus, duration: "1m" },
  stress: {
    executor: "ramping-vus",
    startVUs: 1,
    stages: [
      { duration: "15m", target: 8 },
      { duration: "15m", target: 32 },
      { duration: "1m", target: 0 },
    ],
  },
  soak: { executor: "constant-vus", vus, duration: "30m" },
};
export const options = {
  scenarios: { local: scenarios[mode] },
  thresholds: { checks: ["rate==1"], http_req_failed: ["rate==0"] },
  summaryTrendStats: ["min", "avg", "med", "p(95)", "p(99)", "max"],
};
export default function verifyResponse() {
  const fixed = mode === "fixed-rate" || mode === "fixed-pilot";
  const index = (fixed ? execution.scenario.iterationInTest : __VU + __ITER) % operations.length;
  const operation = mixed ? operations[index] : CASE;
  const id = __ENV.PHASE + "-" + String(__VU) + "-" + String(__ITER);
  const args = {
    headers: { "Content-Type": "application/json", Cookie: COOKIE },
    timeout: "5s",
    redirects: 0,
  };
  if (__ENV.BILLING_KEY && operation !== "settings") {
    args.headers.Authorization = "Bearer " + __ENV.BILLING_KEY;
    delete args.headers.Cookie;
  }
  if (operation === "conversation") {
    if (__ITER % 8 === 0) {
      transcript = [];
      conversation = "";
    }
    transcript.push({ role: "user", content: id });
  }
  const res =
    operation === "settings"
      ? http.get(BASE + "/api/settings", args)
      : http.post(
          BASE + "/v1/chat/completions",
          JSON.stringify({
            model: "bench/synthetic",
            stream: operation === "sse",
            messages: operation === "conversation" ? transcript : [{ role: "user", content: id }],
          }),
          args
        );
  let verified = false;
  try {
    if (operation === "settings") {
      const settings = res.json();
      verified =
        settings.machineId?.length > 0 &&
        settings.runtimePorts?.apiPort === Number(BASE.split(":").pop()) &&
        settings.hasPassword === true &&
        Number.isInteger(settings.settingsRevision) &&
        settings.comboStrategy === "fallback" &&
        Array.isArray(settings.hiddenSidebarItems) &&
        settings.bankedResetAutoApply?.mode === "dry-run" &&
        settings.requireLogin === true &&
        !Object.prototype.hasOwnProperty.call(settings, "password") &&
        res.headers["Cache-Control"]?.includes("no-store");
    } else if (operation === "chat" || operation === "conversation") {
      const content = res.json("choices.0.message.content");
      verified = content === "ok-" + id;
      if (operation === "conversation") {
        const returned = res.headers["X-Conversationid"];
        verified = verified && !!returned && (!conversation || returned === conversation);
        conversation = returned;
        transcript.push({ role: "assistant", content });
      }
    } else {
      const chunks = res.body
        .split(/\r?\n/)
        .filter((line) => line.startsWith("data:"))
        .map((line) => line.slice(5).trim());
      verified =
        chunks.pop() === "[DONE]" &&
        chunks.map((x) => JSON.parse(x).choices?.[0]?.delta?.content || "").join("") ===
          "ok-" + id &&
        res.headers["Content-Type"].includes("text/event-stream");
    }
  } catch (_) {}
  if (!check(res, { "verified reply": (r) => r.status === 200 && verified })) {
    if (__ITER === 0)
      console.error(
        operation,
        res.status,
        res.headers["Content-Type"],
        operation === "settings" ? "settings shape mismatch" : res.body?.slice(0, 120)
      );
    fail("Unexpected response");
  }
  elapsed.add(res.timings.duration);
  bytes.add(res.body.length);
  if (mixed) {
    timings[index].add(res.timings.duration);
    counts[index].add(1);
  }
  if (mode === "endurance" || mode === "overnight-pilot" || mode === "retention") sleep(0.2);
}
export function handleSummary(data) {
  const metrics = Object.fromEntries(
    Object.entries(data.metrics).map(([name, m]) => [name, m.values])
  );
  return { [__ENV.RESULT]: JSON.stringify(metrics, null, 2) };
}
