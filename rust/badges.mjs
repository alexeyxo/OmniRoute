import assert from "node:assert/strict";
import { readFile, writeFile } from "node:fs/promises";
import { BUILTIN_BADGES } from "../src/lib/gamification/badges.ts";
const file = new URL("./schema/badges.json", import.meta.url);
const data = JSON.stringify(BUILTIN_BADGES, null, 2) + "\n";
if (process.argv.includes("--check")) assert.equal(await readFile(file, "utf8"), data);
else await writeFile(file, data);
console.log(BUILTIN_BADGES.length + " built-in badges");
