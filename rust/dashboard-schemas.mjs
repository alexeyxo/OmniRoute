// Build-time snapshot of request constraints used by the React dashboard.
// Zod refinements that aren't represented in JSON Schema are checked in Rust.
import { readFileSync, writeFileSync } from "node:fs";
import { strict as assert } from "node:assert";
import { z } from "zod";
import * as schemas from "../src/shared/validation/schemas.ts";
import * as tiers from "../open-sse/services/tierConfig.ts";
const { tierConfigSchema, DEFAULT_TIER_CONFIG } = tiers.default ?? tiers;
const original = { ...(schemas.default ?? schemas), tierConfigSchema };
const definitions = {
  cliModel: "cliModelConfigSchema",
  "param-filters": "updateParamFilterConfigSchema",
  "cc-alias": "updateCcAliasSettingSchema",
  evalRun: "evalRunSuiteSchema",
  tierConfig: "tierConfigSchema",
  evalSuite: "evalSuiteSaveSchema",
  embeddings: "v1EmbeddingsSchema",
  generation: "v1ImageGenerationSchema",
  speech: "v1AudioSpeechSchema",
  rerank: "v1RerankSchema",
  moderations: "v1ModerationSchema",
  batch: "providersBatchTestSchema",
  resilience: "updateResilienceSchema",
  "thinking-budget": "updateThinkingBudgetSchema",
  "system-prompt": "updateSystemPromptSchema",
  "auto-disable-accounts": "updateAutoDisableAccountsSchema",
  "combo-defaults": "updateComboDefaultsSchema",
  "task-routing": "updateTaskRoutingSchema",
  "model-aliases:POST": "addModelAliasSchema",
  "model-aliases:PUT": "updateModelAliasesSchema",
  "model-aliases:DELETE": "removeModelAliasSchema",
  "provider-models": "providerModelMutationSchema",
};
// Upstream removed two routes still supported by existing Rust clients.
const snapshot = JSON.parse(
  readFileSync(new URL("./schema/legacy-validation.json", import.meta.url))
);
for (const [group, key] of Object.entries(definitions)) {
  const schema = z.toJSONSchema(original[key], {
    io: "input",
    override({ zodSchema: s, jsonSchema: o }) {
      if (s._zod.def.coerce) o.coerce = true;
      if (s._zod.def.type === "string" && s.safeParse?.(" abc ").data === "abc") o.trim = true;
    },
  });
  delete schema.$schema;
  snapshot[group] = schema;
}
snapshot.tierDefaults = DEFAULT_TIER_CONFIG;
const path = new URL("./dashboard-schemas.json", import.meta.url);
const text = JSON.stringify(snapshot, null, 2) + "\n";
if (process.argv.includes("--check"))
  assert.equal(
    readFileSync(path, "utf8"),
    text,
    "Run node --import tsx/esm rust/dashboard-schemas.mjs"
  );
else writeFileSync(path, text);

import * as constants from "../open-sse/config/constants.ts";
const { DEFAULT_API_LIMITS, PROVIDER_PROFILES } = constants.default ?? constants;
assert(DEFAULT_API_LIMITS && PROVIDER_PROFILES);
const limits = new URL("./resilience-defaults.json", import.meta.url);
const json =
  JSON.stringify({ profiles: PROVIDER_PROFILES, defaults: DEFAULT_API_LIMITS }, null, 2) + "\n";
if (process.argv.includes("--check")) assert.equal(readFileSync(limits, "utf8"), json);
else writeFileSync(limits, json);

import * as providerCatalog from "../src/shared/constants/providers.ts";
const { FREE_PROVIDERS, OAUTH_PROVIDERS } = providerCatalog.default ?? providerCatalog;
const groups = new URL("./provider-groups.json", import.meta.url);
const groupsJSON =
  JSON.stringify(
    { free: Object.keys(FREE_PROVIDERS).sort(), oauth: Object.keys(OAUTH_PROVIDERS).sort() },
    null,
    2
  ) + "\n";
if (process.argv.includes("--check")) assert.equal(readFileSync(groups, "utf8"), groupsJSON);
else writeFileSync(groups, groupsJSON);
