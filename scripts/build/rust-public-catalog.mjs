// Snapshot public registry metadata without endpoints, secrets or local paths.
import assert from "node:assert/strict";
import { format, resolveConfig } from "prettier";
import { readFileSync, writeFileSync } from "node:fs";
import { NOAUTH_PROVIDERS } from "../../src/shared/constants/providers/noauth.ts";
import { REGISTRY } from "../../open-sse/config/providerRegistry.ts";
import {
  SEARCH_PROVIDERS,
  summarizeSearchFreeQuotas,
} from "../../open-sse/config/searchRegistry.ts";
import { CLI_TOOL_IDS, getCliToolCommandCandidates } from "../../src/shared/services/cliRuntime.ts";
import { getRegisteredEndpointAdapterStatuses } from "../../src/lib/providerModels/endpointAdapterAvailability.ts";
import { familyCanonicalOf } from "../../src/lib/providerFamilyAgg.ts";
const commands = Object.fromEntries(
  CLI_TOOL_IDS.map((id) => [
    id,
    getCliToolCommandCandidates(id).filter((s) => /^[a-z0-9][a-z0-9-]*$/.test(s)),
  ])
);
const catalog = {},
  aliases = {},
  families = {};
for (const { id, alias: prefix, models, authType, format } of Object.values(REGISTRY)) {
  const alias = prefix || id;
  aliases[id] = alias;
  const family = familyCanonicalOf(id);
  if (family !== id) families[id] = family;
  if (models?.length)
    catalog[alias] = {
      id,
      alias,
      name: id.charAt(0).toUpperCase() + id.slice(1),
      authType: authType || "unknown",
      format: format || "openai",
      models: models.map((m) => ({ id: m.id, name: m.name || m.id, custom: false })),
    };
}
const adapters = Object.fromEntries(
  [...new Set([...Object.keys(aliases), ...Object.values(aliases), "unknown"])].map((id) => [
    id,
    getRegisteredEndpointAdapterStatuses(id),
  ])
);
const data = {
  adapters,
  noAuth: Object.values(NOAUTH_PROVIDERS)
    .flatMap((p) => [p.id, p.alias])
    .filter(Boolean),
  commands,
  catalog,
  aliases,
  families,
  freeTier: summarizeSearchFreeQuotas(Object.values(SEARCH_PROVIDERS)),
};
const file = new URL("../../rust/schema/public-catalog.json", import.meta.url);
const json = await format(JSON.stringify(data, null, 2), {
  ...(await resolveConfig(file)),
  parser: "json",
});
if (process.argv.includes("--check")) assert.equal(readFileSync(file, "utf8"), json);
else writeFileSync(file, json);
