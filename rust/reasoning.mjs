// Build the offline rule schema and model capability index from the pinned TS reference.
import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { z } from "zod";
const home = await mkdtemp(join(tmpdir(), "omni-reasoning-catalog-"));
Object.assign(process.env, { HOME: home, DATA_DIR: home });
try {
  const { createReasoningRoutingRuleSchema, simulateReasoningRoutingSchema } =
    await import("../src/shared/validation/schemas/reasoningRouting.ts");
  const { getResolvedModelCapabilities } = await import("../src/lib/modelCapabilities.ts");
  const { REGISTRY } = await import("../open-sse/config/providerRegistry.ts");
  const { CODEX_MAX_ALIAS_MODELS, CODEX_ULTRA_ALIAS_MODELS } =
    await import("../open-sse/executors/codex/reasoningSuffix.ts");
  const properties = (schema) => Object.entries(z.toJSONSchema(schema).properties);
  const output = {
    create: properties(createReasoningRoutingRuleSchema),
    simulate: properties(simulateReasoningRoutingSchema),
    max: [...CODEX_MAX_ALIAS_MODELS],
    ultra: [...CODEX_ULTRA_ALIAS_MODELS],
    supported: [],
    unsupported: [],
    tiers: {},
  };
  for (const p of Object.values(REGISTRY)) {
    for (const m of p.models ?? []) {
      if (typeof m?.id !== "string") continue;
      const key = p.id + "/" + m.id;
      const capabilities = getResolvedModelCapabilities(key);
      if (capabilities.supportsThinking === true) output.supported.push(key);
      if (capabilities.supportsThinking === false) output.unsupported.push(key);
      if (m.supportedThinkingEfforts?.length) output.tiers[key] = m.supportedThinkingEfforts;
    }
  }
  const path = new URL("./schema/reasoning.json", import.meta.url);
  const value = JSON.stringify(output, null, 2) + "\n";
  if (process.argv.includes("--check")) assert.equal(await readFile(path, "utf8"), value);
  else await writeFile(path, value);
  console.log("Reasoning model registry", output.supported.length, output.unsupported.length);
} finally {
  await rm(home, { recursive: true, force: true });
}
