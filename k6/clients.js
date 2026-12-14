// Сравнение CPU и памяти при одинаковом числе клиентов и запросов. Все клиенты
// раз в 1,5 с запускают по одному запросу чата, SSE или настроек по очереди.
import execution from "k6/execution";
import { sleep } from "k6";
import { Counter, Trend } from "k6/metrics";
import verifyResponse, { handleSummary } from "./compare.js";

export { handleSummary };
const periodMs = 1500;
const late = new Counter("overruns");
const lag = new Trend("start_lag_ms", true);
export const options = {
  scenarios: {
    scheduled: {
      executor: "per-vu-iterations",
      vus: Number(__ENV.CLIENTS),
      iterations: Number(__ENV.ROUNDS),
      maxDuration: "2m",
    },
  },
  thresholds: { checks: ["rate==1"], http_req_failed: ["rate==0"] },
  summaryTrendStats: ["min", "avg", "med", "p(95)", "p(99)", "max"],
};

export default function scheduledRequest() {
  const slot = execution.scenario.startTime + __ITER * periodMs;
  lag.add(Math.max(0, Date.now() - slot));
  verifyResponse();
  const remaining = slot + periodMs - Date.now();
  late.add(remaining < 0 ? 1 : 0);
  if (remaining > 0) sleep(remaining / 1000);
}
