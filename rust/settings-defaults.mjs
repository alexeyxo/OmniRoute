// Snapshot only the public release defaults from a disposable, empty database.
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
const temp = await mkdtemp(join(tmpdir(), "omni-settings-defaults-"));
const output = new URL("./settings-defaults.json", import.meta.url);
try {
  for (const k of Object.keys(process.env))
    if (!["PATH", "TMPDIR"].includes(k)) delete process.env[k];
  Object.assign(process.env, { DATA_DIR: temp, HOME: temp, NODE_ENV: "test" });
  const { getSettings } = await import("../src/lib/db/settings.ts");
  const { maskSecretSettings, SETTINGS_SECRET_KEYS } =
    await import("../src/lib/api/settingsSecrets.ts");
  const { resetDbInstance } = await import("../src/lib/db/core.ts");
  const data = maskSecretSettings(await getSettings());
  resetDbInstance();
  for (const key of ["password", "machineId", ...SETTINGS_SECRET_KEYS]) assert(!data[key], key);
  const stable =
    JSON.stringify(
      Object.fromEntries(Object.entries(data).sort(([a], [b]) => a.localeCompare(b, "en"))),
      null,
      2
    ) + "\n";
  if (process.argv.includes("--check")) assert.equal(await readFile(output, "utf8"), stable);
  else await writeFile(output, stable);
} finally {
  await rm(temp, { force: true, recursive: true });
}
