// Repeat the paced chat, SSE and settings mix in a single disposable Rust store.
// The short pilot exercises the same reporting, crash and recovery steps.
import assert from "node:assert/strict";
import { writeFile, rename, mkdtemp } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { largestTables, leakCheck, snapshot } from "./resources.mjs";

export function overnightPlan(args) {
  const [suite, duration] = args;
  if (suite === "overnight-pilot" && args.length === 1) return { windows: 2, seconds: 5 };
  if (suite !== "overnight" && suite !== "overnight-pilot") return null;
  assert(
    suite === "overnight" && args.length === 2 && /^[2-6]h$/.test(duration),
    "Choose overnight-pilot or supply an explicit duration, e.g. overnight 2h"
  );
  return { windows: Number(duration[0]) * 60, seconds: 60 };
}

// Count setup and recovery requests too. Every prompt in this workload is
// unique and only non-streaming chat goes through the persistent cache.
export async function verifyAccounting(home, hits, chatHits) {
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(join(home, "data/storage.sqlite"), { readOnly: true });
  try {
    db.exec("PRAGMA busy_timeout=5000; BEGIN");
    for (const table of [
      "usage_history",
      "native_cost",
      "call_logs",
      "native_route_events",
      "agentic_conversations",
      "conversation_turn_nodes",
    ]) {
      const { n } = db.prepare("SELECT count(*) n FROM " + table).get();
      assert.equal(n, hits, table);
    }
    const { input, output } = db
      .prepare("SELECT sum(tokens_input) input,sum(tokens_output) output FROM usage_history")
      .get();
    const cache = db
      .prepare(
        "SELECT hits,misses,evictions,(SELECT count(*) FROM semantic_cache) AS entries FROM native_cache_stats WHERE id=1"
      )
      .get();
    assert.equal(cache.hits, 0);
    assert.equal(cache.misses, chatHits, "cache lookups");
    assert.equal(cache.entries + cache.evictions, chatHits, "cache saves");
    assert.equal(input, hits * 8);
    assert.equal(output, hits * 2);
    assert.deepEqual(db.prepare("PRAGMA foreign_key_check").all(), []);
    assert.equal(db.prepare("PRAGMA quick_check").get().quick_check, "ok");
    return { accountedIncludingWarmup: hits, cacheWritesIncludingWarmup: chatHits };
  } finally {
    db.close();
  }
}

// Prices are USD per million tokens. Each local echo reports 8 input and 2 output.
export async function finances(home, hits) {
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(join(home, "data/storage.sqlite"), { readOnly: true });
  const microUsd = 8 * 3 + 2 * 13;
  try {
    db.exec("PRAGMA busy_timeout=5000; BEGIN");
    for (const [table, column] of [
      ["native_cost", "cost"],
      ["native_route_events", "cost"],
      ["request_cost_ledger", "amount_usd"],
      ["domain_cost_history", "cost"],
    ]) {
      const row = db
        .prepare(
          "SELECT count(*) n, sum(round(" +
            column +
            "*1e6)) total, min(round(" +
            column +
            "*1e6)) minimum FROM " +
            table
        )
        .get();
      assert.equal(row.n, hits, table + " rows");
      assert.equal(row.total, hits * microUsd, table + " total");
      assert.equal(row.minimum, microUsd, table + " minimum charge");
    }
    return { hits, microUsd: hits * microUsd };
  } finally {
    db.close();
  }
}

// Compare non-overlapping groups of up to five windows. A short pilot
// tests reporting only. Growth in a single sample cannot prove a leak.
export function resourceTrend(windows) {
  if (windows.length < 2) return null;
  const count = Math.min(5, Math.floor(windows.length / 2));
  const average = (rows, field) =>
    rows.reduce((n, row) => n + row.resources[field], 0) / rows.length;
  const round = (n) => Number(n.toFixed(2));
  const metrics = {};
  for (const field of ["cpuPct", "meanMiB", "fds", "sqliteMiB"]) {
    const first = average(windows.slice(0, count), field);
    const last = average(windows.slice(-count), field);
    metrics[field] = { first: round(first), last: round(last), delta: round(last - first) };
  }
  return {
    windowsPerGroup: count,
    ...metrics,
    peakFds: Math.max(...windows.map((row) => row.resources.peakFds)),
    peakMiB: Math.max(...windows.map((row) => row.resources.peakMiB)),
  };
}

export async function runOvernight({
  plan,
  home,
  pid,
  profile,
  restart,
  verify,
  windows,
  signal,
  hitCount,
}) {
  const directory = await mkdtemp("target/perf-overnight-");
  const file = join(directory, "report.json");
  console.log("Overnight report", file);
  const pilot = plan.seconds === 5;
  const report = {
    started: new Date().toISOString(),
    status: "running",
    plan,
    clients: 32,
    windows,
  };
  async function save(status) {
    report.status = status;
    report.trend = resourceTrend(windows);
    report.updated = new Date().toISOString();
    report.requests = windows.reduce((total, row) => total + row.requests, 0);
    // An interrupted write leaves the previous complete snapshot readable.
    await writeFile(file + ".tmp", JSON.stringify(report, null, 2) + "\n", { mode: 0o600 });
    await rename(file + ".tmp", file);
  }
  await save("running");
  try {
    await profile("mixed", 8, "smoke");
    const { rssMiB: memory, sqliteMiB: disk, fds: open } = await snapshot(pid, home, true);
    report.baseline = { rssMiB: memory, sqliteMiB: disk, fds: open };
    for (let n = 1; n <= plan.windows; n++) {
      signal.throwIfAborted();
      await profile("mixed", report.clients, pilot ? "overnight-pilot" : "endurance", n);
      await save("running");
    }
    await delay(pilot ? 500 : 15000, undefined, { signal });
    const { rssMiB, sqliteMiB, fds, freeMiB } = await snapshot(pid, home, true);
    report.idle = {
      fds,
      freeMiB,
      rssMiB,
      sqliteMiB,
      leaks: await leakCheck(pid),
      tablesMiB: await largestTables(home),
    };
    signal.throwIfAborted();
    report.beforeRestart = await finances(home, hitCount());
    await save("restarting");
    // Stop only the local child between requests. Reuse its original credentials,
    // provider, port and data directory without rebuilding the fixture.
    await restart();
    report.afterRestart = await finances(home, hitCount());
    assert.deepEqual(report.afterRestart, report.beforeRestart);
    await profile("mixed", 8, "smoke");
    signal.throwIfAborted();
    report.recovery = await verify();
    report.afterProbe = await finances(home, hitCount());
    signal.throwIfAborted();
    if (report.idle.leaks.available) assert.equal(report.idle.leaks.blocks, 0, "leaked blocks");
    await save("passed");
    console.log("Verified restart and accounting", file);
  } catch (error) {
    report.error = error.message;
    await save(signal.aborted ? "interrupted" : "failed");
    throw error;
  }
}
