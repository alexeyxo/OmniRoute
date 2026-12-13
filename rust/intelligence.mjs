import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import {
  PROVIDER_MODELS,
  findRegistryModelById,
  findRegistryScoresAs,
} from "../open-sse/config/providerModels.ts";
import { CODEX_ULTRA_ALIAS_MODELS } from "../open-sse/executors/codex/reasoningSuffix.ts";
import { TIER_TASK_FITNESS } from "../open-sse/services/autoCombo/tierFitness.ts";
const models = [
  ...new Set(
    Object.values(PROVIDER_MODELS)
      .flat()
      .map((m) => m.id)
      .filter(Boolean)
  ),
].sort();
const aliases = {};
for (const m of Object.values(PROVIDER_MODELS).flat()) {
  if (!m.scoresAs) continue;
  const base = findRegistryScoresAs(m.id);
  if (base && findRegistryModelById(base)) aliases[m.id] = base;
}
const snapshot = JSON.parse(
  await readFile(new URL("../config/quality/model-lifecycle.json", import.meta.url), "utf8")
);
const retired = Object.keys(snapshot.retired)
  .filter((k) => snapshot.retired[k].status === "retired")
  .map((k) => k.toLowerCase())
  .sort();
const file = new URL("./schema/intelligence.json", import.meta.url);
const text =
  JSON.stringify({
    models,
    aliases,
    retired,
    ultra: [...CODEX_ULTRA_ALIAS_MODELS],
    tiers: TIER_TASK_FITNESS,
  }) + "\n";
if (process.argv.includes("--check"))
  assert.equal(await readFile(file, "utf8"), text, "Refresh intelligence metadata");
else await writeFile(file, text);
