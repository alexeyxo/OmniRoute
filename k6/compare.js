// Локальный REST-тест OmniRoute. По выбору пользователя сравниваем чат, SSE и
// настройки с 1 и 8 клиентами. Один запрос за итерацию, без паузы или повторов.
import http from "k6/http";
import { check, fail } from "k6";
import { Trend, Counter } from "k6/metrics";
const { BASE, COOKIE, CASE } = __ENV;
if (!/^http:\/\/127\.0\.0\.1:\d+$/.test(BASE)) throw Error("Local servers only");
const elapsed = new Trend("verified_ms", true),
  bytes = new Counter("verified_bytes");
const vus = Number(__ENV.CLIENTS),
  count = Number(__ENV.COUNT);
const mode = __ENV.MODE || "load";
// Six consecutive 20s load windows give each implementation a two-minute profile.
const scenarios = {
  smoke: { executor: "shared-iterations", iterations: count, vus, maxDuration: "30s" },
  load: { executor: "constant-vus", vus, duration: "20s" },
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
  summaryTrendStats: ["min", "avg", "med", "p(95)", "max"],
};
export default function () {
  const id = __ENV.PHASE + "-" + String(__VU) + "-" + String(__ITER);
  const args = {
    headers: { "Content-Type": "application/json", Cookie: COOKIE },
    timeout: "5s",
    redirects: 0,
  };
  const res =
    CASE === "settings"
      ? http.get(BASE + "/api/settings", args)
      : http.post(
          BASE + "/v1/chat/completions",
          JSON.stringify({
            model: "bench/synthetic",
            stream: CASE === "sse",
            messages: [{ role: "user", content: id }],
          }),
          args
        );
  let verified = false;
  try {
    if (CASE === "settings") {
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
    } else if (CASE === "chat") verified = res.json("choices.0.message.content") === "ok-" + id;
    else {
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
        CASE,
        res.status,
        res.headers["Content-Type"],
        CASE === "settings" ? "settings shape mismatch" : res.body?.slice(0, 120)
      );
    fail("Unexpected response");
  }
  elapsed.add(res.timings.duration);
  bytes.add(res.body.length);
}
export function handleSummary(data) {
  const metrics = Object.fromEntries(
    Object.entries(data.metrics).map(([name, m]) => [name, m.values])
  );
  return { [__ENV.RESULT]: JSON.stringify(metrics, null, 2) };
}
