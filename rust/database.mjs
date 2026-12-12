// Generate only the public, installation-independent database defaults and validators.
import assert from "node:assert/strict";
import { mkdtemp, readFile, writeFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import "tsx/esm";
const dir = await mkdtemp(join(tmpdir(), "omni-storage-defaults-"));
try {
  for (const name of Object.keys(process.env))
    if (!["PATH", "LANG", "TMPDIR", "SystemRoot"].includes(name)) delete process.env[name];
  process.env.HOME = process.env.DATA_DIR = dir;
  const { getUserDatabaseSettings } = await import("../src/lib/db/databaseSettings.ts");
  const { databaseSettingsSchema } = await import("../src/shared/validation/settingsSchemas.ts");
  const { z } = await import("zod");
  const defaults = getUserDatabaseSettings();
  assert.equal(defaults.cache.semanticCacheEmbeddingApiKey, "");
  assert.equal(defaults.cache.semanticCacheRedisUrl, "");
  const schemas = {};
  for (const [section, shape] of Object.entries(databaseSettingsSchema.shape)) {
    schemas[section] = z.toJSONSchema(shape.partial(), { io: "input" }).properties;
  }
  const dest = new URL("./schema/database.json", import.meta.url);
  const serialized = JSON.stringify({ defaults, schemas }, null, 2) + "\n";
  if (process.argv.includes("--check"))
    assert.equal(serialized, await readFile(dest, "utf8"), "Refresh database settings");
  else await writeFile(dest, serialized);
} finally {
  await rm(dir, { recursive: true, force: true });
}
