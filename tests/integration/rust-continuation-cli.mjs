import assert from "node:assert/strict";
import { join, dirname } from "node:path";
import { readFile, writeFile, mkdir, symlink, rm } from "node:fs/promises";
const tools = {
  forge: ".forge/config.toml",
  codewhale: ".codewhale/config.toml",
  "deepseek-tui": ".config/deepseek-tui/config.toml",
  smelt: ".smelt/config.json",
  crush: ".config/crush/crush.json",
  jcode: ".jcode/config.toml",
};
export default async function cli({ call, pair, home, origin, bin, db }) {
  const configs = (path) => ["native-config", "ts-config"].map((root) => join(home, root, path));
  const read = async (path) => {
    try {
      const s = await readFile(path, "utf8");
      return path.endsWith(".json") ? JSON.parse(s) : s;
    } catch (e) {
      if (e.code === "ENOENT") return null;
      throw e;
    }
  };
  const compare = async (path) => {
    const [a, b] = await Promise.all(configs(path).map(read));
    assert.deepEqual(a, b, path);
    return a;
  };
  const input = { baseUrl: origin, apiKey: "fixture-token", model: "bench/synthetic" };
  const stamp = db.prepare(
    "SELECT value FROM key_value WHERE namespace='cliToolLastConfig' AND key=?"
  );
  for (const [tool, path] of Object.entries(tools)) {
    const route = "cli-tools/" + tool + "-settings";
    await pair(route, "GET", 200);
    await pair(route, "POST", 400, {});
    await pair(route, "POST", 400, "{");
    await pair(route, "POST", 200, input);
    assert.ok(await compare(path));
    const saved = stamp.get(tool).value;
    assert.ok(Date.parse(JSON.parse(saved)));
    const head = await call(route, "HEAD");
    assert.equal(head.status, 200);
    assert.equal(await head.text(), "");
    assert.equal(stamp.get(tool).value, saved);
    assert.ok(await compare(path));
    await pair(route, "GET", 200);
    await pair(route, "DELETE", 200);
    assert.equal(await compare(path), null);
    assert.equal(stamp.get(tool), undefined);
    await writeFile(join(bin, tool), "#!/bin/sh\necho 1.0.0\n", { mode: 0o700 });
  }
  console.log("6 CLI tools, absent binary, invalid bodies and full write/remove cycle passed");
  for (const [tool, path] of Object.entries(tools)) {
    const route = "cli-tools/" + tool + "-settings";
    await pair(route, "GET", 200);
    await pair(route, "POST", 200, { ...input, apiKey: null });
    await pair(route, "GET", 200);
    assert.ok(await compare(path));
    await pair(route, "DELETE", 200);
    const seed =
      tool === "crush"
        ? { providers: { example: { type: "local" } } }
        : tool === "smelt"
          ? { theme: "blue" }
          : tool === "jcode"
            ? '[ui]\ncolor = "blue"\n'
            : null;
    const legacy = ".deepseek/config.toml";
    if (tool === "codewhale")
      for (const file of configs(legacy)) {
        await mkdir(dirname(file), { recursive: true });
        await writeFile(file, "# old\n");
      }
    if (seed)
      for (const file of configs(path))
        await writeFile(file, typeof seed === "string" ? seed : JSON.stringify(seed));
    await pair(route, "POST", 200, { ...input, models: ["a", "b", "a"] });
    assert.ok(await compare(path));
    if (tool === "codewhale") assert.ok(await compare(legacy));
    await pair(route, "DELETE", 200);
    assert.deepEqual(await compare(path), tool === "jcode" ? seed + "\n" : seed);
    if (tool === "codewhale") assert.equal(await compare(legacy), null);
    if (tool === "jcode") {
      for (const file of configs(path)) await writeFile(file, "[providers.omniroute]\n");
      await pair(route, "POST", 409, input);
      assert.equal(await compare(path), "[providers.omniroute]\n");
    }
  }
  const [file] = configs(tools.forge);
  const outside = join(home, "untouched");
  await writeFile(outside, "untouched");
  await symlink(outside, file);
  try {
    assert.equal((await call("cli-tools/forge-settings", "POST", input)).status, 400);
    assert.equal(await readFile(outside, "utf8"), "untouched");
  } finally {
    await rm(file);
  }
  console.log(
    "CLI provider preservation, legacy config, multi-model, conflict and symlink checks passed"
  );
}
