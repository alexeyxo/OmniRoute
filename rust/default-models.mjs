// Snapshot the public built-in catalog on an empty, isolated store.
import assert from "node:assert/strict";
import { mkdtempSync, rmSync, writeFileSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
const dir = mkdtempSync(join(tmpdir(), "omni-defaults-"));
Object.assign(process.env, {
  DATA_DIR: dir,
  HOME: dir,
  ARENA_ELO_SYNC_ENABLED: "false",
  OPENROUTER_PROVIDER_STATS_ENABLED: "false",
  DISABLE_SQLITE_AUTO_BACKUP: "true",
  REQUIRE_API_KEY: "false",
});
// Resolve the same offline fallback used when remote model discovery is unavailable.
globalThis.fetch = async () => new Response("offline", { status: 503 });
try {
  const { aiHordeImageCatalog } = await import("../open-sse/services/aihordeImageCatalog.ts");
  aiHordeImageCatalog.setFetch(async () => Response.json([]));
  const { getUnifiedModelsResponse } = await import("../src/app/api/v1/models/catalog.ts");
  const res = await getUnifiedModelsResponse(new Request("http://127.0.0.1/api/v1"));
  assert.equal(res.status, 200);
  const { data } = await res.json();
  assert.ok(data.length);
  for (const row of data) delete row.created;
  const file = new URL("./schema/default-models.json", import.meta.url);
  if (process.argv.includes("--check")) assert.deepEqual(JSON.parse(readFileSync(file)), data);
  else writeFileSync(file, JSON.stringify(data, null, 2) + "\n");
} finally {
  rmSync(dir, { recursive: true, force: true });
}
