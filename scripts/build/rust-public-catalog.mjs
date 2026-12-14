// Snapshot public registry metadata without endpoints, secrets or local paths.
import assert from "node:assert/strict";
import { format, resolveConfig } from "prettier";
import { readFileSync, writeFileSync } from "node:fs";
import { NOAUTH_PROVIDERS } from "../../src/shared/constants/providers/noauth.ts";
import { REGISTRY } from "../../open-sse/config/providerRegistry.ts";
import {
  SEARCH_PROVIDERS,
  getSearchCredentialFallbacks,
  summarizeSearchFreeQuotas,
} from "../../open-sse/config/searchRegistry.ts";
import { CLI_TOOL_IDS, getCliToolCommandCandidates } from "../../src/shared/services/cliRuntime.ts";
import { getRegisteredEndpointAdapterStatuses } from "../../src/lib/providerModels/endpointAdapterAvailability.ts";
import { familyCanonicalOf } from "../../src/lib/providerFamilyAgg.ts";
import { FETCH_PROVIDERS } from "../../src/app/api/search/providers/fetchProviders.ts";
import { WEB_FETCH_FREE_QUOTA } from "../../open-sse/config/webFetchProviders.ts";
import { ollamaModels } from "../../open-sse/config/ollamaModels.ts";
import { buildAliasMaps } from "../../src/app/api/v1/models/catalogProviderMaps.ts";
import { buildConnectedProviders } from "../../src/app/api/launch/providers/connectedProviders.ts";
import { HERMES_AGENT_ROLES } from "../../src/lib/cli-helper/config-generator/hermes-agent.ts";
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
const { aliasToProviderId } = buildAliasMaps();
const launchProviders = Object.fromEntries(
  Object.keys(aliasToProviderId).map((provider) => [
    provider,
    buildConnectedProviders([{ provider }], [], []).providers[0] ?? null,
  ])
);
const searchCatalog = [
  ...Object.values(SEARCH_PROVIDERS).map(
    ({ id, name, costPerQuery, freeMonthlyQuota, searchTypes, disabled }) => ({
      id,
      name,
      kind: "search",
      costPerQuery,
      freeMonthlyQuota,
      searchTypes,
      disabled,
      fallbacks: getSearchCredentialFallbacks(id),
    })
  ),
  ...FETCH_PROVIDERS.map((p) => ({
    ...p,
    kind: "fetch",
    freeMonthlyQuota: WEB_FETCH_FREE_QUOTA[p.id].monthly,
  })),
];
const data = {
  hermesRoles: HERMES_AGENT_ROLES.map(({ id }) => id),
  launchProviders,
  searchCatalog,
  ollamaModels,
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
