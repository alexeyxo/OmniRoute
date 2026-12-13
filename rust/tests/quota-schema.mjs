// Run with node --import tsx/esm rust/tests/quota-schema.mjs [--check].
import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { z } from "zod";
import * as schemas from "../../src/shared/schemas/quota.ts";
import { knownProviders, getKnownPlan } from "../../src/lib/quota/planRegistry.ts";

// Keep field order for Zod's issue paths even when Rust parses objects as sorted maps.
function ordered(schema) {
  delete schema.$schema;
  if (schema.properties) {
    schema.fields = Object.entries(schema.properties).map(([key, child]) => [
      key,
      schema.required?.includes(key) ?? false,
      ordered(child),
    ]);
    delete schema.properties;
    delete schema.required;
    delete schema.additionalProperties;
  }
  if (schema.items) ordered(schema.items);
  return schema;
}
const spec = { plans: knownProviders().map(getKnownPlan) };
for (const name of [
  "GroupCreate",
  "PoolCreate",
  "PoolUpdate",
  "PlanUpsert",
  "SchedulesReplace",
  "QuotaPreviewQuery",
]) {
  spec[name] = ordered(z.toJSONSchema(schemas[name + "Schema"]));
}
const file = new URL("../schema/quota.json", import.meta.url);
const data = JSON.stringify(spec, null, 2) + "\n";
if (process.argv.includes("--check")) assert.equal(readFileSync(file, "utf8"), data);
else writeFileSync(file, data);
