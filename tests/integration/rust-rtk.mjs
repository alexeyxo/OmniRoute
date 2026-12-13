import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { randomBytes, createHash } from "node:crypto";
import {
  mkdir,
  mkdtemp,
  readFile,
  realpath,
  writeFile,
  rm,
  stat,
  symlink,
  rename,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { SignJWT } from "jose";
import "tsx/esm";

const home = await realpath(await mkdtemp(join(tmpdir(), "omni-rtk-")));
const project = join(home, ".rtk"),
  data = join(home, "native"),
  reference = join(home, "reference");
const original = process.cwd();
const env = {
  PATH: process.env.PATH,
  HOME: home,
  API_PORT: "0",
  JWT_SECRET: randomBytes(32).toString("hex"),
  INITIAL_PASSWORD: randomBytes(24).toString("hex"),
  STORAGE_ENCRYPTION_KEY: randomBytes(32).toString("hex"),
  ARENA_ELO_SYNC_ENABLED: "false",
  OPENROUTER_PROVIDER_STATS_ENABLED: "false",
  DISABLE_SQLITE_AUTO_BACKUP: "true",
};
Object.assign(process.env, env, { DATA_DIR: reference });
delete process.env.OMNIROUTE_RTK_TRUST_PROJECT_FILTERS;
await mkdir(reference);
const server = spawn(resolve("target/debug/omniroute"), ["--server"], {
  cwd: home,
  env: { ...env, DATA_DIR: data },
  stdio: ["ignore", "pipe", "inherit"],
});
const exit = once(server, "exit");
let closeDbInstance;
try {
  const first = await Promise.race([
    once(server.stdout, "data"),
    exit.then(() => {
      throw Error("Server exited");
    }),
  ]);
  const base = new URL(first[0].toString().trim().split(" ")[1]).origin;
  const login = await fetch(base + "/api/auth/login", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ password: env.INITIAL_PASSWORD }),
  });
  assert.equal(login.status, 200);
  const cookie = login.headers.get("set-cookie").split(";")[0];
  const jwt = await new SignJWT({ authenticated: true })
    .setProtectedHeader({ alg: "HS256" })
    .setExpirationTime("1h")
    .sign(new TextEncoder().encode(env.JWT_SECRET));
  const { GET } = await import("../../src/app/api/context/rtk/filters/route.ts");
  const { POST } = await import("../../src/app/api/context/rtk/import/route.ts");
  const { loadRtkFilters } =
    await import("../../open-sse/services/compression/engines/rtk/filterLoader.ts");
  ({ closeDbInstance } = await import("../../src/lib/db/core.ts"));
  process.chdir(home);
  const root = base + "/api/context/rtk/";
  let n = 0;
  function normalize(data, dir) {
    for (const d of data.diagnostics ?? []) d.path = d.path.replace(dir, "<data>");
    return data;
  }
  async function compare(body, status = 200) {
    const method = body === undefined ? "GET" : "POST",
      url = root + (method === "GET" ? "filters" : "import");
    const request = (cookie) =>
      new Request(url, {
        method,
        headers: { cookie, "content-type": "application/json" },
        body: typeof body === "string" ? body : JSON.stringify(body),
      });
    const ts = await (method === "GET" ? GET : POST)(request("auth_token=" + jwt));
    const rust = await fetch(request(cookie));
    const expected = normalize(await ts.json(), reference),
      actual = normalize(await rust.json(), data);
    n++;
    assert.equal(ts.status, status, "TypeScript #" + n + " " + JSON.stringify(expected.error));
    assert.equal(rust.status, status, "Rust #" + n + " " + JSON.stringify(actual.error));
    try {
      assert.deepEqual(actual, expected);
    } catch (error) {
      console.error("RTK pair #" + n + " " + error.message.slice(0, 1400));
      throw error;
    }
    return actual;
  }
  const check = async (content, status = 200) => compare({ action: "validate", content }, status);
  const install = async (content, overwrite = false, status = 200) =>
    compare({ action: "install", content, overwrite }, status);
  const file = (dir) => join(dir, "rtk", "filters.toml");
  const global = async (name, contents) => {
    for (const dir of [data, reference]) await writeFile(join(dir, "rtk", name), contents);
    loadRtkFilters({ refresh: true });
  };
  assert.equal((await fetch(root + "filters")).status, 401);
  assert.equal((await fetch(root + "import", { method: "POST", body: "{}" })).status, 401);
  const clean = await compare();
  assert.equal(clean.filters.length, 56);
  assert.deepEqual(clean.diagnostics, []);
  for (const body of [
    "{",
    null,
    [],
    { action: "bad", content: "a" },
    { action: "validate", content: "" },
    { action: "install", content: "a", extra: true },
    { action: "validate", content: "a", overwrite: null },
  ])
    await compare(body, 400);
  const prefix = "schema_version=1\n";
  for (const bad of [
    "foo = blah",
    "hello",
    "a = [broken, 2]",
    "[bad",
    "a = [1, invalid]",
    "a = [true",
    "a = [1,",
    'x = "oops',
    "a = true\na = false",
    "[filters.x]\nmatch_command = ???",
    "a = ",
    "x = [a]",
    "x = {abc=bad}",
    "not = [valid",
    "schema_version=2",
    prefix,
    prefix + "unknown=42",
    prefix + "[filters.a]\nstrip_ansi=true",
    prefix + "[filters.a]\nmatch_command='git'\nwrong=true",
    prefix + "[filters.a]\nmatch_command='git'\nmax_lines=-1",
    prefix + "[filters.a]\nmatch_command='['",
    prefix + "[filters.a]\nmatch_command='(a+)+'",
    prefix +
      "[filters.a]\nmatch_command='git'\nstrip_lines_matching=['x']\nkeep_lines_matching=['y']",
    prefix + "[filters.a]\nmatch_command='git'\n[[tests.orphan]]\nname='x'\ninput=''\nexpected=''",
    prefix +
      "[filters.a]\nmatch_command='git'\n[[tests.a]]\nname='x'\ninput=''\nexpected=''\nunknown=true",
    "я".repeat(524289),
  ])
    await check(bad, 400);
  const pack = (id, command, fields, examples = []) =>
    "[filters." +
    id +
    "]\nmatch_command=" +
    JSON.stringify(command) +
    "\n" +
    fields +
    "\n" +
    examples
      .map(
        ([input, expected], i) =>
          "[[tests." +
          id +
          "]]\nname='case " +
          i +
          "'\ninput=" +
          JSON.stringify(input) +
          "\nexpected=" +
          JSON.stringify(expected) +
          "\n"
      )
      .join("");
  const sample =
    prefix +
    pack(
      "z-last",
      "^git status",
      "description='project status'\nstrip_ansi=true\nstrip_lines_matching=['^noise','^PASS$','^exit code 0$']\nreplace=[{pattern='duration: ([0-9]+)ms',replacement='t=$1ms'}]\nmatch_output=[{pattern='all good',message='ok',unless='error'}]\nhead_lines=2\ntail_lines=1\nmax_lines=4\non_empty='empty'",
      [
        [
          "noise\r\n\x1b[32mduration: 72ms\x1b[0m\nPASS\nexit code 0\n",
          "t=72ms\nPASS\nexit code 0",
        ],
        ["noise\na\nb\nc\nd\n", "a\nb\n... (1 lines omitted)\nd"],
        ["ALL GOOD", "ok"],
        ["all good\nerror", "all good\nerror"],
        ["noise", "empty"],
      ]
    ) +
    pack("alpha", "cargo test", "filter_stderr=true\nkeep_lines_matching=['^result']", [
      ["header\nresult 1\nPANIC at exit\nPASS", "result 1\nPANIC at exit\nPASS"],
      ["line 1\nPASS", "line 1\nPASS"],
    ]) +
    pack("unused", "kubectl", "filter_stderr=true");
  const result = await check(sample);
  assert(result.passed);
  assert.deepEqual(
    result.filters.map((x) => x.id),
    ["z-last", "alpha", "unused"]
  );
  assert.equal(result.warnings.length, 3);
  assert.equal((await check(sample.replace("t=72ms", "wrong"))).passed, false);
  await install(sample.replace("t=72ms", "wrong"), false, 400);
  for (const dir of [data, reference]) await assert.rejects(stat(file(dir)), { code: "ENOENT" });
  assert.equal((await install(sample)).backupCreated, false);
  const catalog = await compare();
  assert.equal(catalog.filters.length, clean.filters.length + 3);
  assert.equal(catalog.filters[0].id, "alpha");
  assert.equal(catalog.diagnostics.length, 3);
  const second =
    prefix +
    pack("next", "npm install", "truncate_lines_at=5\nmax_lines=1", [
      ["🍏🍏🍏🍏🍏🍏\nlast", "🍏🍏...\n... (1 lines truncated)"],
    ]);
  await install(second, false, 400);
  for (const dir of [data, reference]) assert.equal(await readFile(file(dir), "utf8"), sample);
  assert.equal((await install(second, true)).backupCreated, true);
  for (const dir of [data, reference]) {
    assert.equal(await readFile(file(dir), "utf8"), second);
    assert.equal(await readFile(file(dir) + ".bak", "utf8"), sample);
    if (process.platform !== "win32") {
      assert.equal((await stat(file(dir))).mode & 0o777, 0o600);
      assert.equal((await stat(file(dir) + ".bak")).mode & 0o777, 0o600);
      assert.equal((await stat(join(dir, "rtk"))).mode & 0o777, 0o700);
    }
  }
  await compare();
  for (const [field, input, expected] of [
    ["tail_lines=0", "one\ntwo", "... (2 lines omitted)"],
    ["head_lines=1", "one\ntwo", "one\n... (1 lines omitted)"],
    ["head_lines=1\ntail_lines=1\nmax_lines=1", "one\ntwo\nthree", "one\n... (2 lines truncated)"],
    ["truncate_lines_at=2", "abc🔥", "ab"],
    ["replace=[{pattern='(x)',replacement='$$:$&:$1'}]", "x x", "$:x:x $:x:x"],
    ["keep_lines_matching=['^OK']", "OK\nnoise\ncritical failure", "OK\ncritical failure"],
    ["strip_lines_matching=['^\\s*$']", "hi\n\n", "hi"],
  ])
    assert((await check(prefix + pack("demo", "docker", field, [[input, expected]]))).passed);
  const minimal = {
    id: "short",
    label: "Short",
    match: { outputTypes: ["demo"] },
    category: "generic",
  };
  const legacy = {
    id: "legacy",
    name: "Legacy",
    commandTypes: ["cli"],
    priority: 90,
    category: "shell",
  };
  await global("filters.json", JSON.stringify([minimal, legacy]));
  assert.deepEqual(
    (await compare()).filters.slice(0, 3).map((f) => f.id),
    ["next", "legacy", "short"]
  );
  await mkdir(project);
  const custom = JSON.stringify({ ...minimal, id: "project" });
  await writeFile(join(project, "filters.json"), custom);
  await writeFile(join(project, "filters.toml"), sample);
  const refresh = async () => {
    loadRtkFilters({ refresh: true });
    return compare();
  };
  assert.equal((await refresh()).diagnostics.length, 2);
  const hash = (str) => createHash("sha256").update(str).digest("hex");
  await writeFile(
    join(project, "trust.json"),
    JSON.stringify({ trustedFiltersSha256: hash(custom), filtersTomlSha256: hash(sample) })
  );
  assert.equal((await refresh()).filters[0].source, "project");
  await writeFile(join(project, "filters.toml"), second);
  assert.match((await refresh()).diagnostics[0].message, /changed/);
  await global("filters.toml", sample.replace("t=72ms", "wrong"));
  assert((await compare()).diagnostics.some((d) => d.message.includes("inline tests failed")));
  await global("filters.json", JSON.stringify([{ id: "bad" }, legacy]));
  await compare();
  await global("filters.json", JSON.stringify({ ...minimal, priority: 200 }));
  await compare();
  for (const raw of ["{", "", "{bad", "[{]", '{"bad":true,}', "private-marker", "not-json"]) {
    await global("filters.json", raw);
    assert((await compare()).diagnostics.some((d) => d.message.endsWith("Invalid JSON syntax")));
  }
  await global("filters.json", "null");
  await compare();
  const { GET: discover } = await import("../../src/app/api/context/rtk/discover/route.ts");
  const { GET: learn } = await import("../../src/app/api/context/rtk/learn/route.ts");
  const { GET: raw } = await import("../../src/app/api/context/rtk/raw-output/[id]/route.ts");
  async function compareGet(path, status = 200) {
    const url = root + path;
    const id = path.split("/")[1];
    const handler = id ? raw : path.startsWith("learn") ? learn : discover;
    const ts = await handler(new Request(url, { headers: { cookie: "auth_token=" + jwt } }), {
      params: Promise.resolve({ id }),
    });
    const rust = await fetch(url, { headers: { cookie } });
    n++;
    assert.equal(ts.status, status, path);
    assert.equal(rust.status, status, path);
    assert.equal(rust.headers.get("content-type"), ts.headers.get("content-type"), path);
    // Native middleware adds no-store even when the direct Next handler omits it.
    assert.equal(rust.headers.get("cache-control"), "no-store", path);
    if (id && status === 200) {
      assert.equal(ts.headers.get("cache-control"), "no-store", path);
      const text = await rust.text();
      assert.equal(text, await ts.text());
      return text;
    }
    const actual = await rust.json(),
      expected = await ts.json();
    try {
      assert.deepEqual(actual, expected);
    } catch (err) {
      console.error("RTK pair #" + n + " " + path + " " + err.message.slice(0, 1500));
      throw err;
    }
    return actual;
  }
  const pointer = "a1".repeat(12);
  for (const path of ["discover", "learn?command=npm", "raw-output/" + pointer]) {
    assert.equal((await fetch(root + path)).status, 401);
  }
  await compareGet("raw-output/" + pointer, 404);
  for (const id of ["wrong", "f".repeat(23), "F".repeat(24), "g".repeat(24)])
    await compareGet("raw-output/" + id, 400);
  await compareGet("learn", 400);
  await compareGet("learn?command=%20%20", 400);
  await compareGet("learn?command=🔥");
  await compareGet("learn?command=" + encodeURIComponent("a.b [x] $test ? + (args)"));
  assert.equal((await compareGet("discover")).sampleCount, 0);
  async function log(number, slug, id, output, metadata, bucket = true) {
    for (const base of [data, reference]) {
      const dir = join(base, "rtk", "raw-output", bucket ? id.slice(0, 2) : "");
      await mkdir(dir, { recursive: true });
      const prefix = join(dir, number + "-" + slug + "-" + id);
      await writeFile(prefix + ".log", output);
      if (metadata !== undefined) await writeFile(prefix + ".meta.json", metadata);
    }
  }
  const out1 =
    "npm info 20\r\nnpm info 20\r\nfoo@1.2.3 14ms\nError: E500 failed\nDone 12\n[2025-01-01 10:00:00] abcdef123\nfoo\nfoo panic\nonly here\nonly here\n";
  const out2 =
    "npm info 42\nbar@1.2.4 28ms\nError: E401 failed\nDone 10\n[2026-01-01 10:00:00] 123456789\nfoo\n雪❄️\n";
  const otherId = "bc".repeat(12);
  await log(100, "npm__test", pointer, "legacy", undefined, false);
  assert.equal(await compareGet("raw-output/" + pointer), "legacy");
  await log(101, "unused", pointer, out1, JSON.stringify({ command: " NPM test " }));
  await log(102, "npm_test", otherId, out2, "bad json", false);
  await log(103, "npm__test", "12".repeat(12), "npm info 33\nAdded 2 packages\n", "{}");
  await log(104, "other", "0a".repeat(12), "npm info 17\ncompiling...", "{}");
  await log(105, "blank", "de".repeat(12), " \t\n", "{}");
  assert.equal(await compareGet("raw-output/" + pointer), out1);
  assert.equal(await compareGet("raw-output/" + otherId), out2);
  const found = await compareGet("discover");
  assert.equal(found.sampleCount, 5);
  assert(!found.candidates.some((c) => c.pattern.includes("only here")));
  assert.equal(found.candidates[0].hits, 4);
  const draft = await compareGet("learn?command=%20npm%20test%20");
  assert.equal(draft.sampleCount, 4);
  assert(draft.filter.rules.dropPatterns.some((p) => p.includes("npm info")));
  assert(!draft.filter.rules.dropPatterns.some((p) => p === "^foo" || /Error|Done/.test(p)));
  assert(draft.filter.preserve.errorPatterns.length >= 2);
  for (const limit of [
    "1",
    "2.8",
    "0.6",
    "0",
    "-1",
    "bad",
    "Infinity",
    "0x03",
    "1e4",
    "3&limit=1",
  ]) {
    await compareGet("discover?limit=" + limit);
    await compareGet("learn?command=npm-test&limit=" + limit);
  }
  if (process.platform !== "win32") {
    const id = "03".repeat(12);
    for (const base of [data, reference]) {
      const dir = join(base, "rtk", "raw-output");
      const outside = join(base, "fixtures");
      await mkdir(outside);
      await writeFile(join(outside, "108-other-" + id + ".log"), "outside fixture");
      await symlink(file(base), join(dir, "106-link-" + id + ".log"));
      await symlink(outside, join(dir, "03"));
      await writeFile(join(outside, "metadata.json"), JSON.stringify({ command: "outside" }));
      await symlink(
        join(outside, "metadata.json"),
        join(dir, "100-npm__test-" + pointer + ".meta.json")
      );
    }
    await compareGet("raw-output/" + id, 404);
    assert.equal((await compareGet("discover")).sampleCount, 5);
    assert.equal((await compareGet("learn?command=outside")).sampleCount, 0);
    for (const base of [data, reference]) {
      const dir = join(base, "rtk", "raw-output");
      await rename(dir, join(base, "fixtures", "03"));
      await writeFile(
        join(base, "fixtures", "03", "107-other-" + id + ".log"),
        "unrelated fixture"
      );
      await symlink(join(base, "fixtures"), dir);
    }
    await compareGet("raw-output/" + id, 404);
    assert.equal((await compareGet("discover")).sampleCount, 0);
  }
  // Two dashboard tabs installing into an empty store: exactly one wins
  // and the rejected request must not replace it or make a backup.
  await rm(file(data));
  await rm(file(data) + ".bak");
  const packs = [sample, second];
  const attempts = await Promise.all(
    packs.map(async (content) => {
      const res = await fetch(root + "import", {
        method: "POST",
        headers: { cookie, "content-type": "application/json" },
        body: JSON.stringify({ action: "install", content }),
      });
      return { status: res.status, body: await res.json() };
    })
  );
  assert.deepEqual(attempts.map((a) => a.status).sort(), [200, 400]);
  const winner = attempts.findIndex((a) => a.status === 200);
  assert.equal(attempts[winner].body.backupCreated, false);
  assert.match(attempts[1 - winner].body.error.message, /confirm overwrite/);
  assert.equal(await readFile(file(data), "utf8"), packs[winner]);
  await assert.rejects(stat(file(data) + ".bak"), { code: "ENOENT" });
  console.log(n + " paired RTK HTTP checks passed, concurrent native install passed");
} finally {
  process.chdir(original);
  closeDbInstance?.();
  server.kill("SIGTERM");
  await exit;
  await rm(home, { recursive: true, force: true });
}
