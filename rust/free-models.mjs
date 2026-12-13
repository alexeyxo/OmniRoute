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

// Keep identity and registry order for stable ELO ties. Scores, connection
// health and custom models always come from the running server's database.
const { NOAUTH_PROVIDERS, OAUTH_PROVIDERS, APIKEY_PROVIDERS } =
  await import("../src/shared/constants/providers.ts");
const { REGISTRY } = await import("../open-sse/config/providerRegistry.ts");
const { buildFamilyCanonicalOf } = await import("../src/lib/providerFamilyAgg.ts");
const providers = [];
for (const [category, records] of [
  ["noauth", NOAUTH_PROVIDERS],
  ["oauth", OAUTH_PROVIDERS],
  ["apikey", APIKEY_PROVIDERS],
]) {
  for (const [id, { name, icon, color, textIcon }] of Object.entries(records)) {
    if (category !== "noauth" && !providerHasFreeModels(id)) continue;
    providers.push({
      id,
      name,
      icon,
      color,
      textIcon,
      category,
      models: (REGISTRY[id]?.models ?? []).map(({ id, name }) => [id, name]),
    });
  }
}
const families = Object.fromEntries(
  [...buildFamilyCanonicalOf()].filter(([id, key]) => id !== key)
);
const noauth = Object.values(NOAUTH_PROVIDERS)
  .flatMap((p) => [p.id, p.alias])
  .filter((k) => typeof k === "string" && /^[a-z0-9._-]+$/i.test(k));
const rankingFile = new URL("./schema/ranking-providers.json", import.meta.url);
const snapshot = JSON.stringify({ providers, families, noauth }) + "\n";
if (process.argv.includes("--check"))
  assert.equal(await readFile(rankingFile, "utf8"), snapshot, "Refresh provider ranking metadata");
else await writeFile(rankingFile, snapshot);
