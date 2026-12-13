// Capture release data at build time. The native server needs no Node runtime.
import { readFile, writeFile, mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import assert from "node:assert/strict";
const temp = await mkdtemp(join(tmpdir(), "omni-relay-catalog-"));
try {
  process.env.DATA_DIR = temp;
  process.env.DISABLE_SQLITE_AUTO_BACKUP = "true";
  const { generateProviderPluginManifest } =
    await import("../open-sse/config/providerPluginManifestRegistry.ts");
  const { injectServiceModelsIntoManifest } =
    await import("../src/app/api/v1/provider-plugin-manifest/route.ts");
  const { INJECTION_PATTERNS } = await import("../src/shared/utils/inputSanitizer.ts");
  const base = generateProviderPluginManifest();
  const registry = await injectServiceModelsIntoManifest(
    base,
    () => [],
    () => false
  );
  const rules = INJECTION_PATTERNS.map(({ pattern, severity }) => [pattern.source, severity]);
  for (const [name, data] of Object.entries({ "relay-manifest": registry, "relay-rules": rules })) {
    const url = new URL("./schema/" + name + ".json", import.meta.url);
    const bytes = JSON.stringify(data) + "\n";
    if (process.argv.includes("--check"))
      assert.ok((await readFile(url, "utf8")) === bytes, name + " is stale");
    else await writeFile(url, bytes);
  }
  console.log(base.providers.length, registry.providers.length, rules.length);
} finally {
  await rm(temp, { recursive: true, force: true });
}
