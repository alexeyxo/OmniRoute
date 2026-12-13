// Generate only the public built-in catalog. Network updates require explicit consent.
import { mkdtemp, rm, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import assert from "node:assert/strict";
import "tsx/esm";
const dir = await mkdtemp(join(tmpdir(), "omni-radar-"));
process.env.DATA_DIR = dir;
process.env.HOME = dir;
try {
  const { getRadarCatalog } = await import("../src/lib/radar/index.ts");
  const { entries } = getRadarCatalog({ getFlag: () => false });
  const { RadarFeedSchema: catalog } = await import("../src/lib/radar/feedSchema.ts");
  const { FREE_CATALOG_CURATED_AT: curatedAt } =
    await import("../open-sse/config/freeModelCatalog.data.ts");
  const { z } = await import("zod");
  const { RadarIntelFeedSchema: intel } = await import("../src/lib/radar/intelFeedSchema.ts");
  const { RadarOffersFeedSchema: offers } = await import("../src/lib/radar/offersFeedSchema.ts");
  const { RadarReferralsFeedSchema: referrals } =
    await import("../src/lib/radar/referralsFeedSchema.ts");
  const { PromotionSchema: promotion, FeedEnvelopeSchema: promotions } =
    await import("../src/lib/radar/promotionsSchema.ts");
  const schemas = {};
  for (const [name, schema] of Object.entries({
    catalog,
    intel,
    offers,
    referrals,
    promotions,
    promotion,
  })) {
    schemas[name] = z.toJSONSchema(schema, { io: "input", unrepresentable: "any" });
  }
  await save("./schema/radar-feeds.json", schemas);
  await save("./schema/radar-catalog.json", { curatedAt, entries });
  const {
    FREE_MODEL_BUDGETS,
    FREE_TIER_BOOSTS,
    FREE_QUOTA_UNIT,
    FREE_QUOTA_UNIT_BY_POOL,
    RETIRED_FREE_ROWS,
  } = await import("../open-sse/config/freeModelCatalog.ts");
  const { REGISTRY } = await import("../open-sse/config/providerRegistry.ts");
  const { listNoCredentialProviders } =
    await import("../src/shared/utils/providerCredentialRequirement.ts");
  // Verify that projecting the shared catalog reconstructs every release row in order.
  assert.deepEqual(
    entries.map(({ enabled, origin, ...row }) => JSON.parse(JSON.stringify(row))),
    FREE_MODEL_BUDGETS.map(({ hardStopGuaranteed, ...row }) => JSON.parse(JSON.stringify(row)))
  );
  const hardStops = {};
  for (const m of FREE_MODEL_BUDGETS)
    if (m.hardStopGuaranteed !== undefined)
      hardStops[m.provider + ":" + m.modelId] = m.hardStopGuaranteed;
  const retired = RETIRED_FREE_ROWS.filter((m) => m.lastListedMonthlyTokens > 0).map(
    ({ provider, modelId, poolKey, lastListedMonthlyTokens, retiredAt }) => ({
      provider,
      modelId,
      poolKey,
      lastListedMonthlyTokens,
      retiredAt,
    })
  );
  await save("./schema/free-tier.json", {
    hardStops,
    retired,
    boosts: FREE_TIER_BOOSTS,
    units: FREE_QUOTA_UNIT,
    byPool: FREE_QUOTA_UNIT_BY_POOL,
    providers: Object.keys(REGISTRY).sort(),
    noCredentialProviders: listNoCredentialProviders(),
  });
  async function save(path, data) {
    const file = new URL(path, import.meta.url);
    const content = JSON.stringify(data, null, 2) + "\n";
    if (process.argv.includes("--check"))
      assert.equal(content, await readFile(file, "utf8"), "Refresh Radar catalog");
    else await writeFile(file, content);
  }
} finally {
  await rm(dir, { recursive: true, force: true });
}
