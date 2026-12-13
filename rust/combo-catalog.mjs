// Export only the release's built-in builder metadata. Use an isolated empty DB,
// then synthetic connections to enumerate the providers hidden until configured.
import assert from "node:assert/strict";
import { mkdtemp, readFile, writeFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
const home = await mkdtemp(join(tmpdir(), "omniroute-combo-catalog-"));
Object.assign(process.env, {
  HOME: home,
  DATA_DIR: home,
  DISABLE_SQLITE_AUTO_BACKUP: "true",
  ARENA_ELO_SYNC_ENABLED: "false",
  OPENROUTER_PROVIDER_STATS_ENABLED: "false",
});
const { getDbInstance, closeDbInstance } = await import("../src/lib/db/core.ts");
try {
  const { getComboBuilderOptions } = await import("../src/lib/combos/builderOptions.ts");
  const { invalidateDbCache } = await import("../src/lib/db/readCache.ts");
  const { AI_PROVIDERS, SELF_HOSTED_CHAT_PROVIDER_IDS } =
    await import("../src/shared/constants/providers.ts");
  const db = getDbInstance();
  assert.equal(db.prepare("select count(*) n from provider_connections").get().n, 0);
  const { prepareVirtualAutoComboInputs } =
    await import("../open-sse/services/autoCombo/virtualFactory.ts");
  const { DEFAULT_WEIGHTS } = await import("../open-sse/services/autoCombo/scoring.ts");
  const { MODE_PACKS } = await import("../open-sse/services/autoCombo/modePacks.ts");
  const {
    AUTO_TEMPLATE_VARIANTS,
    AUTO_SUFFIX_VARIANTS,
    AUTO_FAMILY_IDS,
    resolveBuiltinAutoSpec,
    resolveBuiltinAutoMaterialization,
  } = await import("../open-sse/services/autoCombo/builtinCatalog.ts");
  const { AUTO_CATEGORIES, AUTO_TIERS, tierToWeightVariant, parseAutoSuffix } =
    await import("../open-sse/services/autoCombo/suffixComposition.ts");
  const { VALID_VARIANTS } = await import("../open-sse/services/autoCombo/autoPrefix.ts");
  const { MODEL_FAMILIES } = await import("../open-sse/services/autoCombo/modelFamily.ts");
  const { classifyTier } = await import("../open-sse/services/tierResolver.ts");
  const { getResolvedModelCapabilities, createModelCapabilityResolutionSnapshot } =
    await import("../src/lib/modelCapabilities.ts");
  const snapshot = createModelCapabilityResolutionSnapshot();
  const templates = {},
    materialized = { auto: { pack: "default" } },
    listing = [];
  const describe = (spec) => {
    const variant =
      tierToWeightVariant(spec.tier) ||
      spec.variant ||
      (spec.category && spec.category !== "chat" ? "smart" : "default");
    return {
      ...spec,
      pack:
        {
          smart: "quality-first",
          coding: "quality-first",
          fast: "ship-fast",
          cheap: "cost-saver",
          offline: "offline-friendly",
          chaos: "chaos-mode",
          reliability: "reliability-first",
        }[variant] || "default",
    };
  };
  for (const name of new Set([
    ...Object.keys(AUTO_TEMPLATE_VARIANTS),
    ...AUTO_SUFFIX_VARIANTS,
    ...[
      ...MODEL_FAMILIES,
      ...VALID_VARIANTS,
      ...AUTO_CATEGORIES.flatMap((c) => [c, ...AUTO_TIERS.map((t) => c + ":" + t)]),
    ].map((x) => "auto/" + x),
  ])) {
    const suffix = name.slice(5);
    const resolved = resolveBuiltinAutoMaterialization(name, suffix);
    if (resolved) materialized[name] = describe({ ...resolved.spec, variant: resolved.variant });
    const spec = resolveBuiltinAutoSpec(name, suffix);
    if (!spec.variant && !spec.family && !spec.category) continue;
    if (name === "auto/best-free") spec.tier = "free";
    templates[name] = describe(spec);
  }
  // The dashboard lists flat templates before category aliases. Single-ID
  // lookups use the catalog resolver, which applies additional tier filters.
  const title = (s) => s[0].toUpperCase() + s.slice(1);
  function add(id, name, kind, spec) {
    if (listing.some((entry) => entry.id === id)) return;
    listing.push({
      id,
      name,
      kind,
      variant: kind === "variant" ? (spec.variant ?? null) : null,
      spec: describe(spec),
    });
  }
  add("auto", "Auto", "variant", {});
  for (const variant of VALID_VARIANTS)
    add("auto/" + variant, "Auto " + title(variant), "variant", { variant });
  for (const [id, variant] of Object.entries(AUTO_TEMPLATE_VARIANTS)) {
    add(id, "Auto " + title(variant || "chat"), "template", {
      variant,
      tier: id === "auto/best-free" ? "free" : undefined,
    });
  }
  for (const id of AUTO_SUFFIX_VARIANTS) {
    const { valid, category, tier } = parseAutoSuffix(id.slice(5));
    if (valid)
      add(id, "Auto " + [category, tier].filter(Boolean).map(title).join(" "), "category", {
        category,
        tier,
      });
  }
  for (const id of AUTO_FAMILY_IDS)
    add(id, "Auto " + title(id.slice(5)), "family", { family: id.slice(5) });
  const { regularCandidates, familyCandidates } = await prepareVirtualAutoComboInputs({
    includeResolvedCapabilities: true,
  });
  const candidate = (c) => [
    c.provider,
    c.model,
    c.modelStr,
    c.resolvedReasoning,
    c.resolvedSupportsThinking,
    c.resolvedSupportsVision,
    classifyTier(c.provider, c.model).tier,
    c.resolvedContextLength,
    c.resolvedMaxOutputTokens,
    c.connectionId,
    c.freeAccessExclusion,
  ];
  const { CONNECTION_BILLING_CATALOG } =
    await import("../open-sse/config/connectionBillingCatalog.ts");
  const auto = {
    billing: CONNECTION_BILLING_CATALOG.map(({ provider, authType, billing, overage }) => ({
      provider,
      authType,
      billing,
      overage,
    })),
    templates,
    listing,
    materialized,
    weights: { default: DEFAULT_WEIGHTS, ...MODE_PACKS },
    regular: regularCandidates.map(candidate),
    families: familyCandidates.map(candidate),
  };
  const initial = (await getComboBuilderOptions()).providers;
  const insert = db.prepare(
    "INSERT INTO provider_connections(id,provider,auth_type,is_active,created_at,updated_at) VALUES(?,?,'apikey',1,datetime('now'),datetime('now'))"
  );
  for (const p of Object.keys(AI_PROVIDERS)) insert.run("catalog-" + p, p);
  invalidateDbCache();
  const all = (await getComboBuilderOptions()).providers;
  const providers = {};
  for (const p of [...all, ...initial]) {
    const { connections, activeConnectionCount, modelCount, connectionCount, ...entry } = p;
    providers[p.providerId] = entry;
  }
  const capabilities = {};
  for (const id of [
    ...new Set(Object.values(providers).flatMap((p) => p.models.map((m) => m.id))),
  ].sort()) {
    const c = getResolvedModelCapabilities(
      { provider: "openai-compatible-chat", model: id },
      undefined,
      snapshot
    );
    capabilities[id] = [
      c.contextWindow,
      c.maxOutputTokens,
      c.supportsThinking,
      c.reasoning,
      c.supportsVision,
      classifyTier("openai-compatible-chat", id).tier,
    ];
  }
  const { providerUsesAuthoritativeLiveCatalog } =
    await import("../open-sse/config/providerRegistry.ts");
  const { getModelsByProviderId } = await import("../src/shared/constants/models.ts");
  const authoritative = Object.keys(providers).filter((id) =>
    providerUsesAuthoritativeLiveCatalog(id)
  );
  const models = {};
  for (const id of Object.keys(providers)) {
    const ids = getModelsByProviderId(id).map((m) => m.id);
    if (ids.length) models[id] = ids;
  }
  // Read release constants without executing the source or opening a live provider.
  const ts = (await import("typescript")).default;
  const fileName = "taskFitness.ts";
  const source = ts.createSourceFile(
    fileName,
    await readFile(
      new URL("../open-sse/services/autoCombo/taskFitness.ts", import.meta.url),
      "utf8"
    ),
    ts.ScriptTarget.Latest,
    true
  );
  function literal(node) {
    if (ts.isStringLiteral(node)) return node.text;
    if (ts.isNumericLiteral(node)) return Number(node.text);
    if (ts.isArrayLiteralExpression(node)) return node.elements.map(literal);
    assert(ts.isObjectLiteralExpression(node), "Expected scoring table literal");
    return Object.fromEntries(node.properties.map((p) => [p.name.text, literal(p.initializer)]));
  }
  function constant(name) {
    return literal(
      source.statements
        .filter(ts.isVariableStatement)
        .flatMap((s) => s.declarationList.declarations)
        .find((d) => d.name.text === name).initializer
    );
  }
  const result = {
    selfHosted: [...SELF_HOSTED_CHAT_PROVIDER_IDS],
    fitness: constant("FITNESS_TABLE"),
    boosts: constant("WILDCARD_BOOSTS"),
    auto,
    capabilities,
    models,
    authoritative,
    anonymous: initial.map((p) => p.providerId),
    providers,
  };
  const path = new URL("./schema/combo-catalog.json", import.meta.url);
  const file = JSON.stringify(result) + "\n";
  if (process.argv.includes("--check"))
    assert((await readFile(path, "utf8")) === file, "Stale combo builder catalog");
  else await writeFile(path, file);
  console.log("Combo builder catalog", initial.length, all.length, file.length);
} finally {
  closeDbInstance();
  await rm(home, { recursive: true, force: true });
}
