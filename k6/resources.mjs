// Sample only the isolated server. CPU is cumulative process time divided
// by elapsed wall time, so 100% corresponds to one logical CPU.
import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { once } from "node:events";
import { readdir, stat, statfs } from "node:fs/promises";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";

const run = promisify(execFile);
const mib = (bytes) => Number((bytes / 2 ** 20).toFixed(2));

export async function descriptors(pid) {
  if (process.platform === "linux") return (await readdir("/proc/" + pid + "/fd")).length;
  const { stdout } = await run("lsof", ["-nP", "-a", "-p", String(pid), "-Ff"], { timeout: 4000 });
  // Exclude mappings and pseudo-descriptors such as cwd and txt.
  const count = stdout.match(/^f[0-9]+$/gm)?.length;
  assert(count, "Cannot sample numeric file descriptors");
  return count;
}

export async function snapshot(pid, home, withFds = false) {
  const fds = withFds ? await descriptors(pid) : undefined;
  const { stdout } = await run("ps", ["-p", String(pid), "-o", "rss=,time="]);
  const [kb, clock] = stdout.trim().split(/\s+/);
  const cpu = clock.split(":").reduce((total, unit) => total * 60 + Number(unit), 0);
  assert(Number(kb) > 0 && Number.isFinite(cpu), "Expected ps RSS and cumulative CPU time");
  const fs = await statfs(home);
  assert(fs.bavail * fs.bsize > 30 * 2 ** 30, "Less than 30 GiB free on the test volume");
  const db = join(home, "data", "storage.sqlite");
  const wal = await stat(db + "-wal").catch((error) => {
    if (error.code !== "ENOENT") throw error;
    return { size: 0 };
  });
  return {
    time: performance.now(),
    cpu,
    ...(withFds && { fds, freeMiB: mib(fs.bavail * fs.bsize) }),
    rssMiB: mib(Number(kb) * 1024),
    sqliteMiB: mib((await stat(db)).size + wal.size),
  };
}

export async function monitor(pid, home, runner, start, intervalMs = 5000) {
  let peak = start.rssMiB;
  let peakFds = start.fds;
  let previous = start;
  let integral = 0;
  const done = once(runner, "exit");
  try {
    while (true) {
      const event = await Promise.race([done, delay(intervalMs, null, { ref: false })]);
      const end = await snapshot(pid, home, start.fds !== undefined);
      if (end.fds !== undefined) peakFds = Math.max(peakFds, end.fds);
      peak = Math.max(peak, end.rssMiB);
      integral += ((end.time - previous.time) * (end.rssMiB + previous.rssMiB)) / 2;
      previous = end;
      if (event) {
        assert.equal(event[0], 0, "k6 window failed");
        const seconds = (end.time - start.time) / 1000;
        const cpuSeconds = end.cpu - start.cpu;
        return {
          seconds: Number(seconds.toFixed(2)),
          cpuPct: Number(((cpuSeconds * 100) / seconds).toFixed(2)),
          ...(end.fds !== undefined && { fds: end.fds, peakFds, freeMiB: end.freeMiB }),
          ...((intervalMs < 5000 || end.fds !== undefined) && {
            cpuSeconds: Number(cpuSeconds.toFixed(3)),
            startMiB: start.rssMiB,
            meanMiB: Number((integral / (end.time - start.time)).toFixed(2)),
          }),
          rssMiB: end.rssMiB,
          peakMiB: peak,
          sqliteMiB: end.sqliteMiB,
        };
      }
    }
  } catch (error) {
    if (runner.exitCode === null && !runner.signalCode) runner.kill();
    throw error;
  }
}

export async function leakCheck(pid) {
  if (process.platform !== "darwin") return { available: false };
  const { stdout, code = 0 } = await run("/usr/bin/leaks", ["-q", "--nostacks", String(pid)], {
    timeout: 30000,
    maxBuffer: 4 * 1024 * 1024,
  }).catch((error) => error);
  const match = stdout?.match(/(\d+) leaks? for (\d+) total leaked bytes/);
  if (!match || ![0, 1].includes(code)) return { available: false, code };
  return { available: true, blocks: Number(match[1]), bytes: Number(match[2]) };
}

// Attribute table and index pages after the measurement. The WAL, freelist
// and other unused pages are not counted in these per-table sizes.
export async function largestTables(home) {
  const { DatabaseSync } = await import("node:sqlite");
  const db = new DatabaseSync(join(home, "data", "storage.sqlite"), { readOnly: true });
  try {
    const rows = db
      .prepare(
        `
      SELECT s.tbl_name AS owner, sum(d.pgsize) AS bytes
      FROM dbstat d JOIN sqlite_schema s ON s.name=d.name
      GROUP BY s.tbl_name ORDER BY bytes DESC LIMIT 5
    `
      )
      .all();
    return Object.fromEntries(rows.map(({ owner, bytes }) => [owner, mib(bytes)]));
  } catch (error) {
    if (error.message.includes("no such table: dbstat")) return null;
    throw error;
  } finally {
    db.close();
  }
}
