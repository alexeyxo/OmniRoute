// Maintenance only. Cargo embeds the checked-in snapshot, without running Node.
import { writeFileSync } from "node:fs";
import { REGISTRY } from "../open-sse/config/providerRegistry.ts";
import { EMBEDDING_PROVIDERS } from "../open-sse/config/embeddingRegistry.ts";
import { IMAGE_PROVIDERS } from "../open-sse/config/imageRegistry.ts";
import { MODERATION_PROVIDERS } from "../open-sse/config/moderationRegistry.ts";
import { RERANK_PROVIDERS } from "../open-sse/config/rerankRegistry.ts";
import {
  AUDIO_SPEECH_PROVIDERS,
  AUDIO_TRANSCRIPTION_PROVIDERS,
} from "../open-sse/config/audioRegistry.ts";

const registry = {};
for (const p of Object.values(REGISTRY)) {
  if (p.authType !== "apikey" || p.executor !== "default") continue;
  const claude = p.format === "claude";
  // Gemini and Cohere also expose OpenAI-compatible endpoints.
  const base =
    {
      gemini: "https://generativelanguage.googleapis.com/v1beta/openai",
      cohere: "https://api.cohere.com/compatibility/v1",
    }[p.id] ?? p.baseUrl.replace(/\/(chat\/completions|messages)$/, "");
  const models = {};
  for (const m of p.models) {
    models[m.id] = {
      context: m.contextLength ?? p.defaultContextLength,
      omit: m.unsupportedParams,
    };
  }
  registry[p.id] = {
    alias: p.alias,
    base,
    format: claude ? "anthropic" : "openai",
    api_key_header: p.authHeader === "x-api-key",
    headers: p.headers,
    models,
  };
}
for (const [type, providers] of Object.entries({
  embedding: EMBEDDING_PROVIDERS,
  image: IMAGE_PROVIDERS,
  moderation: MODERATION_PROVIDERS,
  rerank: RERANK_PROVIDERS,
  speech: AUDIO_SPEECH_PROVIDERS,
  transcription: AUDIO_TRANSCRIPTION_PROVIDERS,
})) {
  for (const p of Object.values(providers)) {
    if (!registry[p.id] || p.authHeader !== "bearer" || (p.format && p.format !== "openai"))
      continue;
    for (const m of p.models) registry[p.id].models[m.id] ??= { type, dimensions: m.dimensions };
  }
}
writeFileSync(
  new URL("./registry.json", import.meta.url),
  JSON.stringify(registry, null, 2) + "\n"
);
