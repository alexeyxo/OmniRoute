// Generate the validation metadata and SQLite field mapping for the pinned dashboard.
import { apiKeyAccessAssignSchema } from "../src/shared/validation/schemas/keys.ts";
import { ENDPOINT_CATEGORIES } from "../src/shared/constants/endpointCategories.ts";
import { z } from "zod";
import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { API_KEY_POLICY_FIELDS } from "../src/lib/db/keyTemplates/fieldParsing.ts";
import { RELATED_TABLES } from "../src/lib/db/keyTemplates/policyCore.ts";
import {
  createKeyTemplateSchema,
  updateKeyTemplateSchema,
  createKeyFromPolicySchema,
  keyTemplatePolicySchema,
} from "../src/shared/validation/schemas/keyTemplates.ts";
function ordered(s) {
  if (s.properties)
    s.properties = Object.entries(s.properties).map(([key, v]) => [key, ordered(v)]);
  if (s.items) ordered(s.items);
  for (const item of s.anyOf || s.oneOf || []) ordered(item);
  delete s.$schema;
  return s;
}
function schema(value, replacePolicy = false) {
  const s = z.toJSONSchema(value, { io: "input" });
  if (replacePolicy) s.properties.policy = { policy: true };
  return ordered(s);
}
const result = {
  endpoints: ENDPOINT_CATEGORIES.flatMap(({ id, prefixes }) =>
    prefixes.map((prefix) => [prefix, id])
  ).sort((a, b) => b[0].length - a[0].length),
  access: schema(apiKeyAccessAssignSchema),
  fields: API_KEY_POLICY_FIELDS,
  related: RELATED_TABLES,
  policy: schema(keyTemplatePolicySchema),
  create: schema(createKeyTemplateSchema, true),
  update: schema(updateKeyTemplateSchema, true),
  issue: schema(createKeyFromPolicySchema, true),
};
const path = new URL("./schema/key-templates.json", import.meta.url);
const file = JSON.stringify(result, null, 2) + "\n";
if (process.argv.includes("--check")) assert.equal(readFileSync(path, "utf8"), file);
else writeFileSync(path, file);
