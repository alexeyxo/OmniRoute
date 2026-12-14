// One row per registered Server Edition method. Never infer a comparison from a fetch.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdir, readFile, writeFile, rm } from "node:fs/promises";
import { resolve } from "node:path";
import { registry } from "./rust-evidence.mjs";

const suites = {
  tunnels: "--import tsx tests/integration/rust-tunnel-contracts.mjs",
  lifecycle: "tests/integration/rust-server-lifecycle.mjs",
  video: "--import tsx tests/integration/rust-video-http.mjs",
  releases: "tests/integration/rust-releases.mjs",
  packages: "--import tsx tests/integration/rust-packages.mjs",
  rotation: "--import tsx tests/integration/rust-proxy-rotation.mjs",
  success: "tests/integration/rust-server-success.mjs",
  media: "tests/integration/rust-server-media.mjs",
  actions: "tests/integration/rust-server-actions.mjs",
  remaining: "tests/integration/rust-continuation.mjs remaining",
  stage: "tests/integration/rust-continuation.mjs stage",
  batch: "tests/integration/rust-continuation.mjs batch",
  wave: "tests/integration/rust-continuation.mjs",
  expansion: "tests/integration/rust-expansion.mjs",
  relay: "tests/integration/rust-relay.mjs",
  auth: "tests/integration/rust-dashboard-auth.mjs --webauthn",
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
// These handlers cannot produce a successful 2xx in v3.8.56. Require their
// documented response in paired evidence, independently of the raw 2xx metric.
const terminal = new Map();
function expectStatus(route, verbs, status) {
  for (const verb of verbs.split(" ")) terminal.set(route + "," + verb, String(status));
}
expectStatus("/api/[...omnirouteApiCatchAll]", "GET POST PUT PATCH DELETE HEAD", 404);
expectStatus("/api/v1/[...omnirouteCatchAll]", "GET POST PUT PATCH DELETE HEAD", 404);
expectStatus("/api/cli-tools/guide-settings/[toolId]", "GET", 400);
expectStatus("/api/context/combos/default", "PUT POST", 410);
expectStatus("/api/rate-limit", "GET POST", 308);
expectStatus("/api/settings/oneproxy", "GET POST DELETE", 308);
expectStatus("/api/settings/oneproxy/rotate", "POST", 308);
expectStatus("/api/auth/oidc/login", "GET", 307);
expectStatus("/api/auth/oidc/callback", "GET", 307);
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
const gaps = [
  "route,method,reason,rust_status,paired_status,shape_status,different_ts_rust,suites",
];
const totals = {
  registered: table.size,
  observed: 0,
  success: 0,
  paired: 0,
  pairedSuccess: 0,
  verifiedNon2xx: 0,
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
  const expected = terminal.get(key);
  const verified = expected && paired.has(expected) && !success(rust) && !differences.size;
  if (verified) totals.verifiedNon2xx++;
  if (!verified && (expected || differences.size || !success(paired))) {
    const reason = differences.size
      ? "different"
      : expected
        ? "terminal-mismatch"
        : paired.size
          ? "non-2xx-only"
          : shape.size
            ? "shape-only"
            : "uncompared";
    gaps.push([key, reason, ...[rust, paired, shape, differences, suites].map(format)].join(","));
  }
  if (shape.size && !paired.size) totals.shapeOnly++;
  if (differences.size) totals.different++;
  if (!paired.size && !shape.size && !differences.size) totals.uncompared++;
}
const csv = lines.join("\n") + "\n";
await writeFile(resolve(output, "../server-coverage.csv"), csv);
await writeFile(resolve(output, "../server-open.csv"), gaps.join("\n") + "\n");
console.log(totals);
assert.equal(totals.observed, table.size, "Missing runtime evidence");
// Permit new coverage while rejecting newly differing methods and lost positive checks.
if (process.argv.includes("--check")) {
  for (const [key, status] of terminal) {
    const item = table.get(key);
    assert(item?.paired.has(status), key + " missing reference response " + status);
    assert(!success(item.rust), key + " unexpectedly returned 2xx, review its reference contract");
  }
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
if (process.argv.includes("--contracts")) {
  assert.equal(totals.different, 0, "HTTP differences");
  assert.equal(totals.verifiedNon2xx, terminal.size, "Missing expected non-2xx cases");
  assert.equal(
    totals.pairedSuccess + totals.verifiedNon2xx,
    table.size,
    "Incomplete contract coverage"
  );
}
if (process.argv.includes("--strict")) {
  assert.equal(totals.different, 0, "HTTP differences");
  assert.equal(totals.pairedSuccess, table.size, "Missing successful paired cases");
}
