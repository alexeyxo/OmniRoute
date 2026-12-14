// Render a portable offline comparison from the verified, equally paced runs.
import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import { pathToFileURL } from "node:url";

function number(value, digits = 1) {
  assert(Number.isFinite(value) && value >= 0);
  return value.toLocaleString("ru-RU", {
    minimumFractionDigits: digits,
    maximumFractionDigits: digits,
  });
}

export function clientReport(rows) {
  const levels = [...new Set(rows.map((r) => r.clients))].sort((a, b) => a - b);
  assert(levels.length && rows.length === levels.length * 2);
  const pairs = levels.map((n) => {
    assert(Number.isSafeInteger(n) && n > 0);
    const pair = ["ts", "rust"].map((name) =>
      rows.find((row) => row.clients === n && row.name === name)
    );
    for (const row of pair) {
      assert(row && row.requests > 0 && row.failed === 0 && row.dropped === 0);
      assert.equal(row.requests, (n * rows[0].requests) / rows[0].clients);
      for (const op of ["chat", "sse", "settings"])
        assert.equal(row.operations[op].requests * 3, row.requests);
      assert.equal(row.upstream * 3, row.requests * 2);
    }
    return pair;
  });
  const initial = levels.includes(32) ? 32 : levels[0];
  const types = ["TypeScript", "Rust"];
  function bars(pair, key, title, unit, digits) {
    const values = pair.map((r) => r.resources[key]);
    const max = Math.max(...values, 0.001);
    const lines = values.map(
      (
        v,
        i
      ) => `<div class="line"><span>${types[i]}</span><strong>${number(v, digits)} ${unit}</strong></div>
    <div class="track"><div class="series${i}" style="width:${(100 * v) / max}%"></div></div>`
    );
    return `<article><h2>${title}</h2>${lines.join("")}</article>`;
  }
  const fields = [
    ["CPU на 1 000 запросов, с", (r) => number(r.cpuSecondsPer1k, 2)],
    ["Пик RSS, МиБ", (r) => number(r.resources.peakMiB)],
    ["RSS после 5 с простоя, МиБ", (r) => number(r.idleMiB)],
    ["Чат p95, мс", (r) => number(r.operations.chat.p95Ms, 2)],
    ["SSE p95, мс", (r) => number(r.operations.sse.p95Ms, 2)],
    ["Настройки p95, мс", (r) => number(r.operations.settings.p95Ms, 2)],
    ["Выходы за интервал", (r) => number(r.overruns, 0)],
  ];
  const panels = pairs.map((pair) => {
    const n = pair[0].clients;
    const details = fields.map(
      ([label, value]) =>
        `<tr><th scope="row">${label}</th>${pair.map((r) => `<td>${value(r)}</td>`).join("")}</tr>`
    );
    return `<section id="panel${n}" aria-label="Клиенты ${n}">
      <p class="caption">По ${number(pair[0].requests, 0)} запросов на сервер · По ${number(pair[0].requests / 3, 0)} на каждый тип операции</p>
      <div class="charts">${bars(pair, "cpuPct", "Средняя загрузка CPU", "%", 2)}${bars(pair, "meanMiB", "Средняя память RSS", "МиБ", 1)}</div>
      <table><thead><tr><th>Метрика</th><th>TypeScript</th><th>Rust</th></tr></thead><tbody>${details.join("")}</tbody></table>
    </section>`;
  });
  const controls = levels.map(
    (n) =>
      `<input type="radio" id="n${n}" name="clients" aria-controls="panel${n}" ${n === initial ? "checked" : ""}><label for="n${n}">${n}</label>`
  );
  const visibility = levels.map((n) => `#n${n}:checked ~ #panel${n}{display:block}`);
  const totals = pairs.map(
    ([ts, rs]) =>
      `<tr><th scope="row">${ts.clients}</th>${[ts, rs].map((r) => `<td>${number(r.resources.cpuPct, 2)}</td>`).join("")}${[ts, rs].map((r) => `<td>${number(r.resources.meanMiB)}</td>`).join("")}</tr>`
  );
  return `<!doctype html><html lang="ru"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>OmniRoute · CPU и память</title><style>
*{box-sizing:border-box}body{margin:0;background:#f4f6f8;color:#162739;font:16px/1.4 system-ui,sans-serif;font-variant-numeric:tabular-nums}
main{max-width:920px;margin:auto;padding:36px 24px 56px}header{display:flex;gap:12px;align-items:center;font-weight:700}
.logo{width:24px;height:24px;background:linear-gradient(135deg,#344dc1 45%,transparent 45% 55%,#007860 55%);border-radius:6px}
h1{font-size:clamp(28px,5vw,44px);letter-spacing:-.04em;line-height:1.1;margin:24px 0 14px}h2{font-size:18px;margin:0 0 16px}
p{color:#4b5f70;margin:10px 0 22px}fieldset{border:0;padding:0;min-width:0;margin:0}legend{padding:0;margin:0 0 10px;font-weight:650}
input{position:absolute;opacity:0}label{display:inline-block;padding:8px 18px;margin:0 6px 5px 0;background:white;border:1px solid #c4ced7;border-radius:9px;font-weight:650;cursor:pointer}
input:checked+label{color:white;background:#182e45;border-color:#182e45}input:focus-visible+label{outline:3px solid #d98506;outline-offset:2px}section{display:none}${visibility.join("")}
.charts{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:16px;margin-bottom:18px}article,table{background:white;border:1px solid #dbe2e8;border-radius:15px}article{padding:20px 22px 8px}
.line{display:flex;justify-content:space-between;align-items:baseline}strong{font-size:21px}.track{height:11px;margin:5px 0 15px;background:#eef1f4;border-radius:6px;overflow:hidden}
.series0,.series1{height:100%;border-radius:6px;background:#344dc1}.series1{background:#007860}
table{border-spacing:0;width:100%;font-size:15px;margin-bottom:24px}th,td{text-align:right;padding:9px 16px}th:first-child{text-align:left}tbody th{font-weight:450}td,tbody th{border-top:1px solid #e7edf1}thead th{color:#465b70}
.caption,footer{font-size:14px;color:#45586b}footer{line-height:1.6}
@media(max-width:620px){main{padding:22px 12px}.charts{grid-template-columns:1fr;gap:10px}article{padding:14px 16px 0}table{font-size:13px}td,th{padding:8px 5px}label{padding:7px 12px}}
@media print{label,legend{display:none}article{break-inside:avoid}}
</style><main><header><div class="logo"></div>OmniRoute · Server Edition</header>
<h1>CPU и память под нагрузкой</h1>
<p>TypeScript и Rust на одном компьютере. Каждый клиент отправляет запрос раз в 1,5 секунды. Чат, SSE и настройки чередуются поровну.</p>
<fieldset><legend>Одновременные клиенты</legend>${controls.join("")}${panels.join("")}</fieldset>
<h2>Все уровни нагрузки</h2>
<table><thead><tr><th>Клиенты</th><th>TS<br>CPU %</th><th>Rust<br>CPU %</th><th>TS<br>МиБ</th><th>Rust<br>МиБ</th></tr></thead><tbody>${totals.join("")}</tbody></table>
<footer>100% CPU соответствует одному логическому ядру. RSS показывает физическую память процесса. В сводке приведены средние значения. Шкала каждой диаграммы соответствует большему значению в паре. Замеры памяти проводились каждые 0,5 с. Время p95 включает получение полного ответа. Выход за интервал означает, что запрос не завершился к началу следующего периода. Провайдер отвечает локально без генерации модели.</footer></main></html>`;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const file = process.argv[2] || "target/perf-clients.json";
  assert(file.endsWith(".json"));
  await writeFile(
    file.slice(0, -5) + ".html",
    clientReport(JSON.parse(await readFile(file, "utf8")))
  );
}
