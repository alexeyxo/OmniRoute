// Snapshot the static part of the dashboard's grouped catalog for offline builds.
import { readFileSync, writeFileSync } from "node:fs";
import assert from "node:assert/strict";
import * as constants from "../src/shared/constants/models.ts";
import * as providers from "../src/shared/constants/providers.ts";
import * as embeddings from "../open-sse/config/embeddingRegistry.ts";
import * as images from "../open-sse/config/imageRegistry.ts";
const { PROVIDER_MODELS, PROVIDER_ID_TO_ALIAS } = constants.default ?? constants;
const { AI_PROVIDERS, ALIAS_TO_ID } = providers.default ?? providers;
const catalog = {};
for (const [alias, items] of Object.entries(PROVIDER_MODELS)) {
  const id = ALIAS_TO_ID[alias] || alias;
  catalog[alias] = {
    id,
    provider: AI_PROVIDERS[id]?.name || alias,
    models: items.map((m) => ({
      id: alias + "/" + m.id,
      name: m.name,
      type: "chat",
      custom: false,
    })),
  };
}
for (const [type, items] of [
  ["embedding", (embeddings.default ?? embeddings).getAllEmbeddingModels()],
  ["image", (images.default ?? images).getAllImageModels()],
]) {
  for (const item of items) {
    const alias = type === "embedding" ? item.id.split("/")[0] : item.provider;
    const entry = (catalog[alias] ??= { id: null, provider: alias, models: [] });
    entry.models.push({ id: item.id, name: item.name || item.id, type, custom: false });
  }
}
const path = new URL("./catalog.json", import.meta.url);
const output =
  JSON.stringify({
    catalog,
    aliases: PROVIDER_ID_TO_ALIAS,
    names: Object.fromEntries(Object.entries(AI_PROVIDERS).map(([k, v]) => [k, v.name])),
  }) + "\n";
if (process.argv.includes("--check")) assert.equal(readFileSync(path, "utf8"), output);
else writeFileSync(path, output);

// Resolve registry aliases before fallbacks, just as the provider-scoped route does.
const registry = await import("../open-sse/config/providerRegistry.ts");
const audio = await import("../open-sse/config/audioRegistry.ts");
const { REGISTRY, getRegistryEntry, getProviderCategory } = registry.default ?? registry;
const { getSpeechProviderForConnection } = audio.default ?? audio;
const { getProviderById, getProviderByAlias } = providers.default ?? providers;
const index = {};
const keys = new Set([
  ...Object.keys(AI_PROVIDERS),
  ...Object.keys(REGISTRY),
  ...Object.values(REGISTRY).map((row) => row.alias),
  ...Object.values(AI_PROVIDERS).map((row) => row.alias),
]);
// Unknown providers default to the API-key category. Capture exceptions,
// including aliases, from the same registry used by automatic queue protection.
const oauthPath = new URL("./schema/queue-oauth.json", import.meta.url);
const oauth = [...keys].filter((key) => key && getProviderCategory(key) === "oauth").sort();
const oauthJson = JSON.stringify(oauth, null, 2) + "\n";
if (process.argv.includes("--check")) assert.equal(readFileSync(oauthPath, "utf8"), oauthJson);
else writeFileSync(oauthPath, oauthJson);

for (const key of [...keys].filter(Boolean).sort()) {
  const entry = getRegistryEntry(key) ?? getProviderById(key) ?? getProviderByAlias(key);
  if (!entry?.id) continue;
  const speech = getSpeechProviderForConnection(entry.id);
  index[key] = { id: entry.id, alias: entry.alias || entry.id, speech: speech?.id };
}
const providerPath = new URL("./schema/catalog-providers.json", import.meta.url);
const entryJson = JSON.stringify(index, null, 2) + "\n";
if (process.argv.includes("--check")) assert.equal(readFileSync(providerPath, "utf8"), entryJson);
else writeFileSync(providerPath, entryJson);

// The override API resolves runtime aliases and reserves built-in prefixes,
// including retired providers that do not appear in the model picker.
const { getReservedProviderPrefixes } =
  await import("../src/shared/constants/reservedProviderPrefixes.ts");
const { ALIAS_TO_PROVIDER_ID, resolveProviderAlias } =
  await import("../open-sse/services/providerAlias.ts");
const prefixes = {
  reserved: [...getReservedProviderPrefixes()].sort(),
  aliases: Object.fromEntries(
    Object.keys(ALIAS_TO_PROVIDER_ID)
      .sort()
      .map((alias) => [alias, resolveProviderAlias(alias)])
  ),
};
const prefixPath = new URL("./schema/override-prefixes.json", import.meta.url);
const prefixJson = JSON.stringify(prefixes, null, 2) + "\n";
if (process.argv.includes("--check")) assert.equal(readFileSync(prefixPath, "utf8"), prefixJson);
else writeFileSync(prefixPath, prefixJson);
