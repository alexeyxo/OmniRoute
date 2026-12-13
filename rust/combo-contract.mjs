// Generate the static part of the API contract from this release, without a live database.
import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { z } from "zod";
import {
  createComboSchema,
  updateComboSchema,
  duplicateAutoComboSchema,
} from "../src/shared/validation/schemas/combo.ts";
import { ERROR_CODES } from "../src/shared/constants/errorCodes.ts";
import { NOAUTH_PROVIDERS, AI_PROVIDERS } from "../src/shared/constants/providers.ts";
import { isNoAuthProviderKey } from "../src/shared/utils/noAuthProviders.ts";
import { resolveProviderAlias, ALIAS_TO_PROVIDER_ID } from "../open-sse/services/providerAlias.ts";
import { getProviderModels } from "../open-sse/config/providerModels.ts";
import { getClaudeCodeDefaultModels } from "../open-sse/config/providerRegistry.ts";
import { DEFAULT_MODEL_ALIAS_SEED } from "../src/lib/modelAliasSeed.ts";
const aliases = Object.fromEntries(
  Object.keys(ALIAS_TO_PROVIDER_ID).map((k) => [k, resolveProviderAlias(k)])
);
const providers = new Set([
  ...Object.keys(AI_PROVIDERS),
  ...Object.keys(NOAUTH_PROVIDERS),
  ...Object.keys(aliases),
  ...Object.values(aliases),
]);
const noAuth = [...providers].filter((k) => isNoAuthProviderKey(k, aliases[k])).sort();
const errors = Object.fromEntries(
  Object.entries(ERROR_CODES)
    .filter(([k]) => k.startsWith("COMBO_") || k === "INTERNAL_001")
    .map(([k, { message, category }]) => [k, { code: k, message, category }])
);
const defaults = getClaudeCodeDefaultModels();
function targets(id) {
  return getProviderModels(id).map((m) => [m.id, id + "/" + m.id]);
}
const claude = new Map(targets("cc"));
for (const [k, v] of Object.entries({
  ...defaults,
  default: defaults.sonnet,
  opusplan: defaults.opus,
}))
  if (v && !claude.has(k)) claude.set(k, "cc/" + v);
const schemas = {};
// Intern repeated route and step schemas rather than expanding every combination.
const defs = [],
  ids = new Map();
function ordered(s) {
  if (Array.isArray(s.type)) return ordered({ anyOf: s.type.map((type) => ({ ...s, type })) });
  if (s.properties) s.properties = Object.entries(s.properties).map(([k, v]) => [k, ordered(v)]);
  if (s.items) s.items = ordered(s.items);
  if (typeof s.additionalProperties === "object")
    s.additionalProperties = ordered(s.additionalProperties);
  if (s.propertyNames) s.propertyNames = ordered(s.propertyNames);
  if (s.anyOf) s.anyOf = s.anyOf.map(ordered);
  delete s.$schema;
  const k = JSON.stringify(s);
  if (!ids.has(k)) ids.set(k, defs.push(s) - 1);
  return ids.get(k);
}
for (const [name, s] of Object.entries({
  create: createComboSchema,
  update: updateComboSchema,
  duplicate: duplicateAutoComboSchema,
})) {
  schemas[name] = ordered(
    z.toJSONSchema(s, {
      io: "input",
      unrepresentable: "any",
      override: ({ zodSchema, jsonSchema }) => {
        if (zodSchema._zod.def.checks?.some((c) => c._zod.def.check === "overwrite"))
          jsonSchema.trim = true;
        if (zodSchema._zod.def.coerce) jsonSchema.coerce = true;
      },
    })
  );
}
const result = {
  defs,
  schemas,
  errors,
  aliases,
  noAuth,
  occupied: Object.keys(DEFAULT_MODEL_ALIAS_SEED),
  claude: [...claude],
  cursor: targets("cu"),
};
const path = new URL("./schema/combo-contract.json", import.meta.url);
const file = JSON.stringify(result, null, 2) + "\n";
if (process.argv.includes("--check")) assert.equal(readFileSync(path, "utf8"), file);
else writeFileSync(path, file);
