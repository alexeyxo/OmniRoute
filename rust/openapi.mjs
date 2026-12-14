// Build the embedded documentation from the same YAML parser as the web UI.
import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { GET } from "../src/app/api/openapi/spec/route.ts";

const response = await GET();
assert.equal(response.status, 200);
const spec = await response.json();
assert.ok(spec.endpoints.length && spec.schemas.length);
const file = new URL("./openapi.json", import.meta.url);
if (process.argv.includes("--check")) assert.deepEqual(JSON.parse(readFileSync(file)), spec);
else writeFileSync(file, JSON.stringify(spec, null, 2) + "\n");
