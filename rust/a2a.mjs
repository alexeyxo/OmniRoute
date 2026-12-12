// Export static release metadata only. Rust computes runtime state and answers.
import { readFile, writeFile } from "node:fs/promises";
import assert from "node:assert/strict";
import { buildAgentCardMetadata } from "../src/lib/a2a/agentCardMetadata.ts";
import {
  getCatalog,
  API_SKILL_IDS,
  CLI_SKILL_IDS,
  CONFIG_SKILL_IDS,
} from "../src/lib/agentSkills/catalog.ts";
import {
  AI_PROVIDERS,
  NOAUTH_PROVIDERS,
  AUDIO_ONLY_PROVIDERS,
  EMBEDDING_RERANK_PROVIDER_IDS,
  IMAGE_ONLY_PROVIDER_IDS,
  LOCAL_PROVIDERS,
  SEARCH_PROVIDERS,
  VIDEO_PROVIDER_IDS,
} from "../src/shared/constants/providers.ts";
import { REGISTRY } from "../open-sse/config/providerRegistry.ts";

import { SEARCH_PROVIDERS as SEARCH_REGISTRY } from "../open-sse/config/searchRegistry.ts";
const keyless = [
  ...Object.keys(NOAUTH_PROVIDERS),
  ...Object.values(SEARCH_REGISTRY)
    .filter((s) => s.authType === "none")
    .map((s) => s.id),
];
const providers = Object.entries(AI_PROVIDERS).map(([id, p]) => {
  const r = REGISTRY[id];
  const capabilities = new Set();
  if (r) capabilities.add("chat");
  if (IMAGE_ONLY_PROVIDER_IDS.has(id)) capabilities.add("images");
  if (VIDEO_PROVIDER_IDS.has(id)) capabilities.add("video");
  if (EMBEDDING_RERANK_PROVIDER_IDS.has(id)) {
    capabilities.add("embeddings");
    capabilities.add("rerank");
  }
  if (Object.hasOwn(SEARCH_PROVIDERS, id)) capabilities.add("search");
  if (Object.hasOwn(AUDIO_ONLY_PROVIDERS, id)) capabilities.add("audio");
  if (Object.hasOwn(LOCAL_PROVIDERS, id)) {
    capabilities.add("local");
    capabilities.add("chat");
  }
  if (r?.models?.some((m) => m.supportsVision)) capabilities.add("vision");
  return {
    id,
    name: p.name || id,
    capabilities: [...capabilities].sort(),
    modelCount: r?.models?.length || 0,
  };
});
const catalog = getCatalog();
const metadata = buildAgentCardMetadata("", []);
delete metadata.url;
const output =
  JSON.stringify({
    metadata,
    keyless,
    catalog,
    providers,
    totals: [API_SKILL_IDS.length, CLI_SKILL_IDS.length, CONFIG_SKILL_IDS.length],
  }) + "\n";
const dest = new URL("./a2a.json", import.meta.url);
if (process.argv.includes("--check")) assert.equal(await readFile(dest, "utf8"), output);
else await writeFile(dest, output);
