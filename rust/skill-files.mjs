// Render release templates in a private scratch directory. Never regenerate the
// checkout's editable skill files as a side effect of building or testing.
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { generateAgentSkills } from "../src/lib/agentSkills/generator.ts";
import { getCatalog } from "../src/lib/agentSkills/catalog.ts";
const scratch = await mkdtemp(join(tmpdir(), "omniroute-agent-release-"));
try {
  const report = await generateAgentSkills({ outputDir: scratch, dryRun: false });
  assert.deepEqual(report.errors, []);
  assert.equal(report.generated.length, getCatalog().length);
  const templates = {};
  for (const id of report.generated) {
    const main = await readFile(join(scratch, id, "SKILL.md"), "utf8");
    let reference;
    try {
      reference = await readFile(join(scratch, id, "references", "endpoints.md"), "utf8");
    } catch (e) {
      if (e.code !== "ENOENT") throw e;
    }
    templates[id] = { main, reference };
  }
  const output = JSON.stringify(templates, null, 2) + "\n";
  const dest = new URL("./skill-files.json", import.meta.url);
  if (process.argv.includes("--check")) assert.equal(await readFile(dest, "utf8"), output);
  else await writeFile(dest, output);
} finally {
  await rm(scratch, { recursive: true, force: true });
}
