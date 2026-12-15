// Run from the repository root. Each child owns a fresh database, a fresh
// server and the loopback provider. Do not run a second suite concurrently.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { accessSync, readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";

const fixed = process.argv.includes("--fixed-rate");
const all = process.argv.includes("--all-clients");
assert(!(fixed && all), "Choose one load model per run");
const suite = fixed ? "fixed-rate" : "concurrency";
const [before, after = "target/release/omniroute"] = process.argv
  .slice(2)
  .filter((arg) => arg !== "--all-clients" && arg !== "--fixed-rate");
assert(
  before,
  "Usage: node benchmarks/k6/compare-concurrency.mjs BASELINE [CANDIDATE] [--all-clients | --fixed-rate]"
);
const binaries = { before, after };
for (const binary of Object.values(binaries)) accessSync(binary);

const sha256 = {};
for (const [build, path] of Object.entries(binaries)) {
  sha256[build] = createHash("sha256").update(readFileSync(path)).digest("hex");
}
assert.notEqual(sha256.before, sha256.after, "Expected two different builds");
const levels = fixed ? [128] : all ? [1, 8, 32, 64, 128] : [32, 64, 128];
const windows = [];
for (let trial = 1; trial <= 3; trial++) {
  for (const [i, clients] of levels.entries()) {
    const order = (trial + i) % 2 ? ["before", "after"] : ["after", "before"];
    for (const build of order) {
      const started = new Date().toISOString();
      console.log({ started, trial, clients, build });
      execFileSync(process.execPath, ["benchmarks/k6/run.mjs", suite], {
        stdio: "inherit",
        env: {
          ...process.env,
          CLIENTS: String(clients),
          RUST_BINARY: resolve(binaries[build]),
        },
      });
      const [row] = JSON.parse(readFileSync("target/perf-" + suite + ".json", "utf8"));
      assert.equal(row.clients, clients);
      assert.equal(row.dropped, 0);
      assert.equal(row.failed, 0);
      assert(row.accountedIncludingWarmup >= row.upstream);
      for (const op of Object.values(row.operations)) assert(op.requests >= 1000);
      windows.push({ started, trial, build, ...row });
      writeFileSync(
        "target/" + suite + "-pairs.json",
        JSON.stringify({ sha256, windows }, null, 2) + "\n"
      );
    }
  }
}

const summary = [];
for (const clients of levels) {
  for (const build of Object.keys(binaries)) {
    const rows = windows.filter((r) => r.clients === clients && r.build === build);
    const median = (get) => rows.map(get).sort((a, b) => a - b)[1];
    summary.push({
      clients,
      build,
      rps: median((r) => r.rps),
      cpuPct: median((r) => r.resources.cpuPct),
      cpuSecondsPer1k: +median((r) => (r.resources.cpuSeconds * 1000) / r.requests).toFixed(3),
      peakMiB: median((r) => r.resources.peakMiB),
      chatP95: median((r) => r.operations.chat.p95Ms),
      sseP95: median((r) => r.operations.sse.p95Ms),
      settingsP95: median((r) => r.operations.settings.p95Ms),
    });
  }
}
console.table(summary);
