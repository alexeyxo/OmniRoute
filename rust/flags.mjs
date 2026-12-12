// Public dashboard metadata only. Environment values are resolved at request time.
import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import { FEATURE_FLAG_DEFINITIONS } from "../src/shared/constants/featureFlagDefinitions.ts";
const fields = [
  "key",
  "label",
  "description",
  "category",
  "type",
  "enumValues",
  "defaultValue",
  "requiresRestart",
  "warningLevel",
];
const flags = FEATURE_FLAG_DEFINITIONS.map((def) =>
  Object.fromEntries(
    fields.map((field) => [field, field === "enumValues" ? (def[field] ?? null) : def[field]])
  )
);
assert.equal(new Set(flags.map((f) => f.key)).size, flags.length);
const file = new URL("./schema/flags.json", import.meta.url);
const content = JSON.stringify(flags, null, 2) + "\n";
if (process.argv.includes("--check"))
  assert.equal(
    await readFile(file, "utf8"),
    content,
    "Refresh with node --import tsx/esm rust/flags.mjs"
  );
else await writeFile(file, content);
