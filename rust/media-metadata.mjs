// Resolve static metadata with a clean store, never the operator's local overrides.
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";

const dir = mkdtempSync(join(tmpdir(), "omni-media-catalog-"));
process.env.DATA_DIR = dir;
try {
  const { enrichCatalogModelEntry } = await import("../src/lib/modelMetadataRegistry.ts");
  const { withCatalogDisplayName } = await import("../src/app/api/v1/models/catalogHelpers.ts");
  const { createModelCapabilityResolutionSnapshot } =
    await import("../src/lib/modelCapabilityResolutionSnapshot.ts");
  const snapshot = { capabilityResolutionSnapshot: createModelCapabilityResolutionSnapshot() };
  const catalogs = JSON.parse(readFileSync(new URL("./model-lists.json", import.meta.url)));
  const result = {};
  for (const [type, rows] of Object.entries(catalogs)) {
    result[type] = {};
    for (const { id, provider } of rows) {
      const { name, capabilities } = withCatalogDisplayName(
        enrichCatalogModelEntry({ id, owned_by: provider, type }, undefined, snapshot)
      );
      result[type][id] = { name, capabilities };
    }
  }
  const file = new URL("./schema/media-metadata.json", import.meta.url);
  const json = JSON.stringify(result, null, 2) + "\n";
  if (process.argv.includes("--check"))
    assert.deepEqual(JSON.parse(readFileSync(file)), JSON.parse(json));
  else writeFileSync(file, json);
} finally {
  rmSync(dir, { recursive: true, force: true });
}
