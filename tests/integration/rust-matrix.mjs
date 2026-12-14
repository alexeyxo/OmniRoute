// One row per registered Server Edition method. Never infer a comparison from a fetch.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdir, readFile, writeFile, rm } from "node:fs/promises";
import { resolve } from "node:path";
import { registry } from "./rust-evidence.mjs";

const suites = {
  media: "tests/integration/rust-server-media.mjs",
  actions: "tests/integration/rust-server-actions.mjs",
  remaining: "tests/integration/rust-continuation.mjs remaining",
  stage: "tests/integration/rust-continuation.mjs stage",
  batch: "tests/integration/rust-continuation.mjs batch",
  wave: "tests/integration/rust-continuation.mjs",
  expansion: "tests/integration/rust-expansion.mjs",
  relay: "tests/integration/rust-relay.mjs",
  auth: "tests/integration/rust-dashboard-auth.mjs",
  agents: "tests/integration/rust-cloud-agents.mjs",
  console: "rust/tests/console.mjs",
  rtk: "tests/integration/rust-rtk.mjs",
  ccr: "rust/tests/ccr-restart.mjs",
  policies: "rust/tests/policies.mjs",
  combos: "rust/tests/policies.mjs --combos",
  jobs: "rust/tests/job-worker.mjs",
  dashboard: "rust/tests/dashboard.mjs --native",
  http: "tests/integration/rust-server-contracts.mjs",
};
const table = new Map();
for (const { route, verbs } of registry())
  for (const method of verbs) {
    const key = route + "," + method;
    assert(!table.has(key), key);
    table.set(key, {
      rust: new Set(),
      paired: new Set(),
      shape: new Set(),
      differences: new Set(),
      suites: new Set(),
    });
  }
const output = resolve("target/matrix");
await mkdir(output, { recursive: true });
const queue = Object.entries(suites);
const failed = [];
async function run() {
  while (queue.length) {
    const [name, args] = queue.shift();
    const file = resolve(output, name + ".csv");
    await rm(file, { force: true });
    console.log("Running", name);
    const child = spawn(
      process.execPath,
      ["--import", "./tests/integration/rust-evidence.mjs", ...args.split(" ")],
      {
        env: { ...process.env, RUST_EVIDENCE: file },
        stdio: "inherit",
      }
    );
    const [code] = await once(child, "exit");
    if (code !== 0) failed.push(name);
  }
}
if (!process.argv.includes("--collect")) await Promise.all([run(), run()]);
assert.deepEqual(failed, [], "Integration suites failed");
for (const name of Object.keys(suites)) {
  const file = await readFile(resolve(output, name + ".csv"), "utf8");
  for (const line of file.trim().split("\n")) {
    const [route, method, status, kind] = line.split(",");
    const item = table.get(route + "," + method);
    assert(item && /^[1-5]\d\d$/.test(status), name + " " + line);
    item.suites.add(name);
    item.rust.add(status);
    if (kind === "paired" || kind === "shape") item[kind].add(status);
    else if (/^different-\d{3}$/.test(kind)) item.differences.add(kind.slice(-3) + "/" + status);
    else assert.equal(kind, "observed");
  }
}
const format = (set) => [...set].sort().join(" ");
const lines = ["route,method,rust_status,paired_status,shape_status,different_ts_rust,suites"];
const totals = {
  registered: table.size,
  observed: 0,
  success: 0,
  paired: 0,
  pairedSuccess: 0,
  shapeOnly: 0,
  different: 0,
  uncompared: 0,
};
const success = (set) => [...set].some((code) => code.startsWith("2"));
for (const key of [...table.keys()].sort()) {
  const { rust, paired, shape, differences, suites } = table.get(key);
  lines.push([key, ...[rust, paired, shape, differences, suites].map(format)].join(","));
  if (rust.size) totals.observed++;
  if (success(rust)) totals.success++;
  if (paired.size) totals.paired++;
  if (success(paired)) totals.pairedSuccess++;
  if (shape.size && !paired.size) totals.shapeOnly++;
  if (differences.size) totals.different++;
  if (!paired.size && !shape.size && !differences.size) totals.uncompared++;
}
const csv = lines.join("\n") + "\n";
await writeFile(resolve(output, "../server-coverage.csv"), csv);
console.log(totals);
assert.equal(totals.observed, table.size, "Missing runtime evidence");
// Permit new coverage while rejecting newly differing methods and lost positive checks.
if (process.argv.includes("--check")) {
  const baseline = (await readFile("rust/tests/server-coverage.csv", "utf8")).trim().split("\n");
  assert.equal(baseline.shift(), lines[0]);
  const expected = new Set();
  const regressions = [];
  for (const line of baseline) {
    const [route, method, rust, paired, , differences] = line.split(",");
    const key = route + "," + method,
      now = table.get(key);
    expected.add(key);
    if (!now) continue;
    const oldDiff = new Set(differences.split(" "));
    if ([...now.differences].some((d) => !oldDiff.has(d)))
      regressions.push(key + " new HTTP discrepancy");
    if (success(rust.split(" ")) && !success(now.rust))
      regressions.push(key + " lost Rust success");
    if (success(paired.split(" ")) && !success(now.paired))
      regressions.push(key + " lost successful comparison");
  }
  assert.deepEqual(expected, new Set(table.keys()), "Registration changed");
  assert.deepEqual(regressions, [], "Coverage regression");
}
if (process.argv.includes("--strict")) {
  assert.equal(totals.different, 0, "HTTP differences");
  assert.equal(totals.pairedSuccess, table.size, "Missing successful paired cases");
}
