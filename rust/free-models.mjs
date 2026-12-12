import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import { FREE_MODEL_BUDGETS, grantsFreeAccess } from "../open-sse/config/freeModelCatalog.ts";
import {
  AI_PROVIDERS,
  getProviderById,
  resolveProviderId,
} from "../src/shared/constants/providers.ts";
import { providerHasFreeModels } from "../src/shared/utils/freeModels.ts";
const fields = [
  "provider",
  "modelId",
  "displayName",
  "monthlyTokens",
  "creditTokens",
  "freeType",
  "poolKey",
  "tos",
];
const models = FREE_MODEL_BUDGETS.map((m) => Object.fromEntries(fields.map((k) => [k, m[k]])));
const catalog = {};
for (const m of models) {
  if (grantsFreeAccess(m.freeType)) (catalog[m.provider] ??= []).push(m.modelId);
}
const names = {},
  aliases = {};
for (const key of Object.keys(AI_PROVIDERS).sort()) {
  const p = getProviderById(key);
  if (p?.name) names[key] = p.name;
  for (const id of [key, p?.alias]) {
    if (id && providerHasFreeModels(id)) aliases[id] = resolveProviderId(id);
  }
}
const file = new URL("./schema/free-models.json", import.meta.url);
const content = JSON.stringify({ models, catalog, names, aliases }, null, 2) + "\n";
if (process.argv.includes("--check"))
  assert.equal(await readFile(file, "utf8"), content, "Regenerate the free model catalog");
else await writeFile(file, content);
