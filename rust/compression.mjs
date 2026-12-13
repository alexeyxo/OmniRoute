// Generate immutable catalogs and request schemas in an isolated upstream installation.
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { z } from "zod";
import "tsx/esm";

const dir = await mkdtemp(join(tmpdir(), "omni-catalog-"));
process.env.DATA_DIR = dir;
process.env.HOME = dir;
try {
  const compression = await import("../open-sse/services/compression/index.ts");
  const { getCavemanRuleMetadata } =
    await import("../open-sse/services/compression/cavemanRules.ts");
  const { registerBuiltinCompressionEngines } =
    await import("../open-sse/services/compression/engines/index.ts");
  const { listCompressionEngines } =
    await import("../open-sse/services/compression/engines/registry.ts");
  const { ENGINE_CATALOG } = await import("../open-sse/services/compression/engineCatalog.ts");
  const { deriveDefaultPlan } =
    await import("../open-sse/services/compression/deriveDefaultPlan.ts");
  const { getCompressionSettings, getMcpAccessibilityConfig } =
    await import("../src/lib/db/compression.ts");
  const { listCompressionCombos } = await import("../src/lib/db/compressionCombos.ts");
  const { compressionSettingsUpdateSchema, mcpAccessibilityConfigSchema } =
    await import("../src/shared/validation/compressionConfigSchemas.ts");
  const { compressionComboCreateSchema } = await import("../src/app/api/context/combos/route.ts");
  const { compressionComboUpdateSchema } =
    await import("../src/app/api/context/combos/[id]/route.ts");
  const { assignmentsUpdateSchema } =
    await import("../src/app/api/context/combos/[id]/assignments/route.ts");
  const { buildErrorBody } = await import("../open-sse/utils/error.ts");
  registerBuiltinCompressionEngines();
  const engines = listCompressionEngines().map((e) => ({
    id: e.id,
    name: e.name,
    description: e.description,
    icon: e.icon,
    stackable: e.stackable,
    stackPriority: e.stackPriority,
    metadata: e.metadata,
    configSchema: e.getConfigSchema(),
  }));
  const schemas = {};
  for (const [name, schema] of Object.entries({
    create: compressionComboCreateSchema,
    update: compressionComboUpdateSchema,
    assign: assignmentsUpdateSchema,
    settings: compressionSettingsUpdateSchema,
    accessibility: mcpAccessibilityConfigSchema,
  })) {
    schemas[name] = z.toJSONSchema(schema, {
      io: "input",
      override({ zodSchema: s, jsonSchema: out }) {
        if (s._zod.def.type === "string" && s.safeParse(" abc ").data === "abc") out.trim = true;
      },
    });
  }
  const { rtkFilterSchema } =
    await import("../open-sse/services/compression/engines/rtk/filterSchema.ts");
  const { rtkTomlFileSchema } =
    await import("../open-sse/services/compression/engines/rtk/tomlCompatibility.ts");
  const { loadRtkFilters } =
    await import("../open-sse/services/compression/engines/rtk/filterLoader.ts");
  const { SEVERITY_ALTERNATION, STATUS_MARKER_WORDS } =
    await import("../open-sse/services/compression/engines/rtk/severityVocabulary.ts");
  // Only release data belongs in the binary. Never read the operator's custom packs here.
  const { rtkDetectorCatalog } =
    await import("../open-sse/services/compression/engines/rtk/commandDetector.ts");
  const { severityPatternStrings } =
    await import("../open-sse/services/compression/engines/rtk/severityVocabulary.ts");
  const definitions = loadRtkFilters({ customFiltersEnabled: false, refresh: true });
  const builtin = definitions.map(
    ({ id, name, description, commandTypes, category, priority, source, sourceFormat }) => ({
      id,
      name,
      description,
      commandTypes,
      category,
      priority,
      source,
      sourceFormat,
    })
  );
  assert(builtin.length > 0 && builtin.every((f) => f.source === "builtin"));
  function ordered(schema) {
    const value = z.toJSONSchema(schema, { io: "input" });
    return JSON.parse(
      JSON.stringify(value, (_, v) =>
        v?.properties ? { ...v, order: Object.keys(v.properties) } : v
      )
    );
  }
  const { RetrieveRequestSchema } = await import("../src/shared/validation/compressionRetrieve.ts");
  schemas.retrieve = ordered(RetrieveRequestSchema);
  const { rtkTestSchema } = await import("../src/app/api/context/rtk/test/route.ts");
  const rtkData = {
    preview: ordered(rtkTestSchema),
    builtin,
    detection: rtkDetectorCatalog(),
    priorities: severityPatternStrings(),
    definitions: definitions.map(({ tests, ...definition }) => definition),
    json: ordered(rtkFilterSchema),
    toml: ordered(rtkTomlFileSchema),
    severity: SEVERITY_ALTERNATION,
    status: STATUS_MARKER_WORDS,
  };
  const rtkDest = new URL("./schema/rtk.json", import.meta.url);
  const rtkText = JSON.stringify(rtkData) + "\n";
  if (process.argv.includes("--check"))
    assert.equal(rtkText, await readFile(rtkDest, "utf8"), "Refresh RTK metadata");
  else await writeFile(rtkDest, rtkText);
  const defaults = await getCompressionSettings();
  const [seed] = listCompressionCombos();
  delete seed.createdAt;
  delete seed.updatedAt;
  const { injectCcrProtocolInstruction } =
    await import("../open-sse/services/compression/engines/ccr/protocolInstruction.ts");
  const tool = "omniroute_ccr_retrieve";
  const note = (tools) =>
    injectCcrProtocolInstruction(
      [{ role: "user", content: "[CCR retrieve hash=xyz] [dedup:ref sha=xyz]" }],
      { tools }
    )[0].content;
  const data = {
    protocol: { tool, ccr: note([{ name: tool }]), dedup: note([]) },
    defaults,
    seed,
    accessibility: await getMcpAccessibilityConfig(),
    settingsFields: Object.keys(schemas.settings.properties),
    rtkFields: Object.keys(schemas.settings.properties.rtkConfig.properties),
    schemas,
    engines: { engines },
    rules: { rules: getCavemanRuleMetadata() },
    languages: {
      languages: compression.listSupportedCompressionLanguages(),
      packs: compression.listCavemanRulePacks(),
    },
    plan: Object.entries(ENGINE_CATALOG).map(([id, meta]) => ({
      id,
      priority: meta.stackPriority,
      mode: deriveDefaultPlan({ [id]: { enabled: true } }, true).mode,
    })),
    deprecated: buildErrorBody(
      410,
      "The default compression pipeline is now derived from the engines map. Edit engines at /api/settings/compression."
    ),
  };
  const dest = new URL("./schema/compression.json", import.meta.url);
  const text = JSON.stringify(data, null, 2) + "\n";
  if (process.argv.includes("--check"))
    assert.equal(text, await readFile(dest, "utf8"), "Refresh compression snapshot");
  else await writeFile(dest, text);
} finally {
  await rm(dir, { recursive: true, force: true });
}
