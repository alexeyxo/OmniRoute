import { comparedResponses } from "./rust-evidence.mjs";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";

export const fixture = (name) =>
  readFile(new URL("../unit/compression/fixtures/rtk/structural/" + name, import.meta.url), "utf8");
export async function structuralChecks({ base, cookie, jwt, preview }) {
  const { PUT } = await import("../../src/app/api/settings/feature-flags/route.ts");
  const key = "OMNIROUTE_RTK_STRUCTURAL_RENDERERS_ENABLED";
  async function flag(value) {
    const request = (cookie) =>
      new Request(base + "/api/settings/feature-flags", {
        method: "PUT",
        headers: { cookie, "content-type": "application/json" },
        body: JSON.stringify({ key, value: String(value) }),
      });
    const ts = await PUT(request("auth_token=" + jwt));
    const rust = await fetch(request(cookie));
    assert.equal(ts.status, 200);
    assert.equal(rust.status, 200);
    comparedResponses(ts, rust);
    assert.deepEqual(await rust.json(), await ts.json());
  }
  const run = (command, text, config = {}) =>
    preview(
      { command, text, config: { enableRenderers: true, ...config } },
      200,
      command ?? "inferred"
    );
  const diff = await fixture("diff-multi-file.diff");
  await flag(false);
  assert(!(await run("git diff", diff)).techniquesUsed.includes("rtk-render:unified-diff"));
  await flag(true);
  for (const [command, file, renderer] of [
    ["git diff", "diff-multi-file.diff", "unified-diff"],
    ["git show", "diff-combined-merge.diff"],
    ["git diff", "diff-conflict-markers.diff"],
    ["git diff", "diff-mixed-binary-patch.diff"],
    ["git diff", "diff-mixed-binary.diff"],
    ["git status --porcelain=v1", "git-status-porcelain-v1.txt", "git-status"],
    ["docker logs app", "docker-logs-repeated.log", "repeated-logs"],
    ["jq .", "json-indented-lexemes.txt", "json-compact"],
    ["find . -type f", "listing-find.txt", true],
    ["ls -l", "listing-ls-long.txt", true],
    ["ls -l", "listing-ls-long-error.txt"],
    ["tree", "listing-tree.txt", true],
    ["rg -n foo", "rg-n-interleaved.txt", "search-matches"],
    ["npx jest", "test-jest-green.txt", "test-summary"],
    ["npm exec jest", "test-jest-failure-snapshot.txt"],
    ["pytest", "test-pytest-green.txt", "test-summary"],
    ["python3 -m pytest", "test-pytest-failure.txt"],
    ["vitest run", "test-vitest-green.txt", "test-summary"],
    ["pnpm exec vitest", "test-vitest-green-ansi.txt", "test-summary"],
    ["vitest", "test-vitest-failure-ansi.txt"],
  ]) {
    const text = await fixture(file);
    const out = await run(command, text);
    if (renderer) {
      assert(out.compressed, file);
      if (renderer !== true) assert.deepEqual(out.techniquesUsed, ["rtk-render:" + renderer], file);
    } else {
      assert.equal(out.text, text, file);
      assert.deepEqual(out.rulesApplied, [], file);
    }
  }
  await run("tree", (await fixture("listing-tree.txt")).replaceAll("\n", "\r\n"));
  const lint = await run("eslint lib", "    55:4  warning  unused\n");
  assert.equal(lint.detection.type, "build-eslint");
  assert(lint.detection.matchedPatterns.includes(String.raw`\s+\d+:\d+\s+(?:error|warning)\s+`));
  await preview({ text: diff, command: "git diff", config: { renderers: ["git-diff"] } }, 400);
  const status = await fixture("git-status-porcelain-v1.txt");
  for (const [file, commands] of [
    ["diff-multi-file.diff", [undefined, "cd src && git diff", "git show --stat"]],
    ["listing-tree.txt", [undefined, "tree -a"]],
    [
      "git-status-porcelain-v1.txt",
      ["git status", "git status -sb", "git status --porcelain=v2", "git status -z"],
    ],
    ["rg-n-interleaved.txt", ["rg -N hi", "grep -n hi", "ag foo"]],
    [
      "docker-logs-repeated.log",
      ["docker compose -f x.yml logs api", "docker --context demo logs node"],
    ],
    [
      "json-indented-lexemes.txt",
      ["cat config.json", "aws s3 ls", "aws s3 ls --output=json", "aws s3 ls --output table"],
    ],
    ["test-vitest-green.txt", ["npm test", "CI=true pnpm vitest"]],
    ["test-jest-green.txt", ["yarn test:unit", "npx jest --verbose"]],
    ["test-pytest-green.txt", ["uv run pytest -q", "pytest -v"]],
  ])
    for (const command of commands) await run(command, await fixture(file));
  for (const config of [
    { disabledFilters: ["git-status"] },
    { enabledFilters: ["no"] },
    { applyToToolResults: false },
    { enableRenderers: false },
    { maxCharsPerResult: 1 },
  ])
    await run("git status -s", status, config);
  await run(
    "pytest -v",
    "collected 2 items\ntest_module.py::test_a PASSED [ 50%]\ntest_module.py::test_b PASSED [100%]\n=== 2 passed in 0.11s ===\n"
  );
  for (const text of ['{ "a": 1, }', '{ "a": "bad\\q" }', '[ 9007199254740993, 1.20e-6, " a b " ]'])
    await run("jq .", text);
  for (const text of [
    "{\n" + (" ".repeat(8192) + "\n").repeat(64) + "}",
    '["' + "x".repeat(16385) + '"]',
    "[\n" + "0,\n".repeat(8193) + "0]",
    "[\n" + ('"' + "x".repeat(8192) + '",\n').repeat(64) + "0]",
  ]) {
    const res = await run("jq .", text);
    assert.equal(res.rulesApplied[0], "rtk:structural:over-budget");
  }
  await flag(false);
  return async function customCheck() {
    await flag(true);
    const out = await run("git status", status);
    assert(!out.techniquesUsed.includes("rtk-render:git-status"));
    await flag(false);
  };
}
