// Snapshot metadata for cargo builds without Node. Run with node --experimental-strip-types.
import { writeFileSync, readFileSync } from "node:fs";
import assert from "node:assert/strict";
import { getAllEmbeddingModels } from "../open-sse/config/embeddingRegistry.ts";
import { getAllImageModels } from "../open-sse/config/imageRegistry.ts";
import { getAllMusicModels } from "../open-sse/config/musicRegistry.ts";
import { getAllVideoModels } from "../open-sse/config/videoRegistry.ts";
const data = {
  embedding: getAllEmbeddingModels(),
  image: getAllImageModels(),
  music: getAllMusicModels(),
  video: getAllVideoModels(),
};
const file = new URL("./model-lists.json", import.meta.url);
const json = JSON.stringify(data, null, 2) + "\n";
if (process.argv.includes("--check"))
  assert.deepEqual(JSON.parse(readFileSync(file)), JSON.parse(json));
else writeFileSync(file, json);

import { getBackgroundDegradationConfig } from "../open-sse/services/backgroundTaskDetector.ts";
import { getTaskRoutingConfig } from "../open-sse/services/taskAwareRouter.ts";
const router = readFileSync(
  new URL("../open-sse/services/taskAwareRouter.ts", import.meta.url),
  "utf8"
);
const patterns = router.match(/const TASK_PATTERNS:[^=]+=(\s*\{[\s\S]*?\n\});/)[1];
const tasks = {
  backgroundDegradation: getBackgroundDegradationConfig(),
  taskRouting: getTaskRoutingConfig(),
  patterns: JSON.parse(
    patterns.replace(/(\w+):\s*([\[{])/g, '"$1":$2').replace(/,\s*([\]}])/g, "$1")
  ),
};
const taskFile = new URL("./task-defaults.json", import.meta.url);
if (process.argv.includes("--check")) assert.deepEqual(JSON.parse(readFileSync(taskFile)), tasks);
else writeFileSync(taskFile, JSON.stringify(tasks, null, 2) + "\n");

// Keep registry order and names in sync without embedding endpoints or credentials.
import {
  EMBEDDING_PROVIDERS,
  getEmbeddingProvider,
  deriveEmbeddingProviderForChatProvider,
} from "../open-sse/config/embeddingRegistry.ts";
import { RERANK_PROVIDERS } from "../open-sse/config/rerankRegistry.ts";
import { REGISTRY } from "../open-sse/config/providerRegistry.ts";
import { buildRerankProviderListing } from "../src/lib/memory/embedding/rerankListings.ts";
const selectors = {
  embeddings: Object.entries(EMBEDDING_PROVIDERS).map(([provider, entry]) => ({
    provider,
    hasKey: false,
    models: entry.models.map((m) => ({
      id: provider + "/" + m.id,
      name: m.name,
      dimensions: m.dimensions ?? null,
    })),
  })),
  rerank: Object.entries(RERANK_PROVIDERS).map(([id, entry]) =>
    buildRerankProviderListing(id, entry, false)
  ),
  fallback: Object.keys(REGISTRY).filter(
    (id) => !getEmbeddingProvider(id) && deriveEmbeddingProviderForChatProvider(id, REGISTRY[id])
  ),
};
const selectorsFile = new URL("./schema/memory-providers.json", import.meta.url);
if (process.argv.includes("--check"))
  assert.deepEqual(JSON.parse(readFileSync(selectorsFile)), selectors);
else writeFileSync(selectorsFile, JSON.stringify(selectors, null, 2) + "\n");

// Preserve the dashboard's registry merge order and optional credential policy.
import { providerAllowsOptionalApiKey } from "../src/shared/constants/providers.ts";
import {
  buildRegistryEmbeddingOptions,
  mergeEmbeddingOptions,
} from "../src/app/api/settings/qdrant/embedding-models/catalog.ts";
const quickSelect = mergeEmbeddingOptions(
  data.embedding.map(({ id, name, dimensions }) => ({
    value: id,
    label: id + " - " + name + (dimensions ? " (" + dimensions + "d)" : ""),
    ...(dimensions ? { dimensions } : {}),
  })),
  buildRegistryEmbeddingOptions()
);
const quickFile = new URL("./schema/qdrant-models.json", import.meta.url);
const quickCatalog = {
  models: quickSelect,
  keyless: [...new Set(quickSelect.map((m) => m.value.split("/")[0]))].filter(
    providerAllowsOptionalApiKey
  ),
};
if (process.argv.includes("--check"))
  assert.deepEqual(JSON.parse(readFileSync(quickFile)), quickCatalog);
else writeFileSync(quickFile, JSON.stringify(quickCatalog, null, 2) + "\n");

// The semantic cache speaks the OpenAI embeddings protocol. Preserve aliases and
// distinguish native-invoke providers from providers with an empty model list.
const cacheProviders = Object.fromEntries(
  Object.entries(EMBEDDING_PROVIDERS).map(([id, p]) => [
    id,
    p.nativeInvokeProtocol
      ? null
      : {
          baseUrl: p.baseUrl,
          models: p.models.map((m) => ({
            rawId: m.id,
            name: m.name || m.id,
            dimensions: m.dimensions,
            supportedInputTypes: m.modalities || ["text"],
          })),
        },
  ])
);
const aliases = {};
for (const id of [
  ...Object.keys(REGISTRY),
  "cf",
  "jina",
  "voyage",
  "lm-studio",
  "llamacpp",
  "llama.cpp",
  "paralon",
  "gh",
]) {
  const resolved = getEmbeddingProvider(id);
  if (!resolved || id in cacheProviders) continue;
  const canonical = Object.keys(EMBEDDING_PROVIDERS).find(
    (key) => EMBEDDING_PROVIDERS[key] === resolved
  );
  if (canonical) aliases[id] = canonical;
}
const cacheFile = new URL("./schema/cache-embeddings.json", import.meta.url);
const cacheJson = JSON.stringify({ providers: cacheProviders, aliases }, null, 2) + "\n";
if (process.argv.includes("--check"))
  assert.deepEqual(JSON.parse(readFileSync(cacheFile)), JSON.parse(cacheJson));
else writeFileSync(cacheFile, cacheJson);
