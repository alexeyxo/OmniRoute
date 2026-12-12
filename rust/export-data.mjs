import { writeFileSync } from "node:fs";
import { DEFAULT_PRICING } from "../src/shared/constants/pricing.ts";
import { SEARCH_PROVIDERS } from "../open-sse/config/searchRegistry.ts";
for (const [file, data] of Object.entries({ pricing: DEFAULT_PRICING, search: SEARCH_PROVIDERS })) {
  writeFileSync(
    new URL("./" + file + ".json", import.meta.url),
    JSON.stringify(data, null, 2) + "\n"
  );
}
import { listSuites, getSuite } from "../src/lib/evals/evalRunner.ts";
import { readFileSync } from "node:fs";
import { load } from "js-yaml";
const suites = listSuites().map((s) => getSuite(s.id));
writeFileSync(new URL("./evals.json", import.meta.url), JSON.stringify(suites, null, 2) + "\n");
const raw = load(readFileSync("docs/openapi.yaml", "utf8"));
const endpoints = [];
for (const [path, verbs] of Object.entries(raw.paths)) {
  for (const [method, spec] of Object.entries(verbs)) {
    if (!["get", "post", "patch", "put", "delete"].includes(method)) continue;
    endpoints.push({
      method: method.toUpperCase(),
      path,
      tags: spec.tags || [],
      summary: spec.summary || "",
      description: spec.description || "",
      security: !!spec.security,
      parameters: spec.parameters || [],
      requestBody: !!spec.requestBody,
      responses: Object.keys(spec.responses || {}),
    });
  }
}
writeFileSync(
  new URL("./openapi.json", import.meta.url),
  JSON.stringify(
    {
      info: raw.info,
      servers: raw.servers,
      tags: raw.tags,
      endpoints,
      schemas: Object.keys(raw.components?.schemas || {}),
    },
    null,
    2
  ) + "\n"
);
import { REGISTRY } from "../open-sse/config/providerRegistry.ts";
const oauthModels = Object.fromEntries(
  ["claude", "codex", "kiro", "qwen", "kimi-coding"].map((id) => [
    id,
    REGISTRY[id].models.map((m) => m.id),
  ])
);
writeFileSync(
  new URL("./oauth-models.json", import.meta.url),
  JSON.stringify(oauthModels, null, 2) + "\n"
);

// Capture the literal aliases without executing Next.js database modules.
const aliases = {};
for (const [name, file] of Object.entries({ litellm: "pricingSync", modelsDev: "modelsDevSync" })) {
  const source = readFileSync("src/lib/" + file + ".ts", "utf8");
  const block = source.match(/_PROVIDER_MAP: Record<string, string\[\]> = \{([\s\S]*?)\n\};/)[1];
  aliases[name] = Object.fromEntries(
    Array.from(block.matchAll(/^\s*"?([\w-]+)"?: (\[[^\]]*\])/gm), ([, k, v]) => [k, JSON.parse(v)])
  );
}
writeFileSync(
  new URL("./price-aliases.json", import.meta.url),
  JSON.stringify(aliases, null, 2) + "\n"
);

import { getBuiltInAliases } from "../open-sse/services/modelDeprecation.ts";
writeFileSync(
  new URL("./model-deprecations.json", import.meta.url),
  JSON.stringify(getBuiltInAliases(), null, 2) + "\n"
);
