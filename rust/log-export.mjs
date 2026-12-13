import {
  BIGQUERY_TABLE_SCHEMA,
  BIGQUERY_CLUSTERING_FIELDS,
} from "../src/lib/logExport/destinations/bigquery.ts";
import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import { z } from "zod";
import {
  describeLogExportDestinationTypes,
  listLogExportDestinationTypes,
} from "../src/lib/logExport/registry.ts";
import {
  createDestinationSchema,
  updateDestinationSchema,
} from "../src/lib/logExport/destinationSchemas.ts";

function fields(schema) {
  const data = z.toJSONSchema(schema, { io: "input", unrepresentable: "any" });
  return Object.entries(data.properties).map(([name, def]) => [
    name,
    def,
    data.required?.includes(name) ?? false,
  ]);
}
const spec = {
  bigQueryTable: BIGQUERY_TABLE_SCHEMA,
  clustering: BIGQUERY_CLUSTERING_FIELDS,
  types: describeLogExportDestinationTypes(),
  create: fields(createDestinationSchema),
  update: fields(updateDestinationSchema),
  configs: Object.fromEntries(
    listLogExportDestinationTypes().map((d) => [
      d.id,
      { fields: fields(d.configSchema), secrets: d.secretFields },
    ])
  ),
};
const path = new URL("./schema/log-export.json", import.meta.url);
const value = JSON.stringify(spec, null, 2) + "\n";
if (process.argv.includes("--check")) assert.equal(await readFile(path, "utf8"), value);
else await writeFile(path, value);
console.log("Log export destination types", spec.types.length);
