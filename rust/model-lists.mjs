// Snapshot metadata for cargo builds without Node. Run with node --experimental-strip-types.
import { writeFileSync, readFileSync } from "node:fs";
import assert from "node:assert/strict";
import { getAllEmbeddingModels } from "../open-sse/config/embeddingRegistry.ts";
import { getAllImageModels } from "../open-sse/config/imageRegistry.ts";
import { getAllMusicModels } from "../open-sse/config/musicRegistry.ts";
import { getAllVideoModels } from "../open-sse/config/videoRegistry.ts";
const data = {
  embedding: getAllEmbeddingModels(),
  image: getAllImageModels(),
  music: getAllMusicModels(),
  video: getAllVideoModels(),
};
const file = new URL("./model-lists.json", import.meta.url);
const json = JSON.stringify(data, null, 2) + "\n";
if (process.argv.includes("--check"))
  assert.deepEqual(JSON.parse(readFileSync(file)), JSON.parse(json));
else writeFileSync(file, json);

import { getBackgroundDegradationConfig } from "../open-sse/services/backgroundTaskDetector.ts";
import { getTaskRoutingConfig } from "../open-sse/services/taskAwareRouter.ts";
const router = readFileSync(
  new URL("../open-sse/services/taskAwareRouter.ts", import.meta.url),
  "utf8"
);
const patterns = router.match(/const TASK_PATTERNS:[^=]+=(\s*\{[\s\S]*?\n\});/)[1];
const tasks = {
  backgroundDegradation: getBackgroundDegradationConfig(),
  taskRouting: getTaskRoutingConfig(),
  patterns: JSON.parse(
    patterns.replace(/(\w+):\s*([\[{])/g, '"$1":$2').replace(/,\s*([\]}])/g, "$1")
  ),
};
const taskFile = new URL("./task-defaults.json", import.meta.url);
if (process.argv.includes("--check")) assert.deepEqual(JSON.parse(readFileSync(taskFile)), tasks);
else writeFileSync(taskFile, JSON.stringify(tasks, null, 2) + "\n");
