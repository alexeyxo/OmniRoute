// Generate static provider metadata only. Runtime visibility, credentials, combos and URLs belong to Rust.
import { readFileSync, writeFileSync, mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
const dir = mkdtempSync(join(tmpdir(), "omni-catalog-"));
process.env.DATA_DIR = dir;
process.env.ARENA_ELO_SYNC_ENABLED = "false";
try {
  const { enrichModelForVscode, expandVscodeRawModels } =
    await import("../src/app/api/v1/vscode/[token]/models/route.ts");
  const { expandVscodeServiceTierModels } =
    await import("../src/lib/vscode/serviceTierVariants.ts");
  const { getResolvedModelCapabilities } = await import("../src/lib/modelCapabilities.ts");
  const { getVscodeModelGroupingKey } = await import("../src/lib/vscode/modelPresentation.ts");
  const url = "http://localhost/api/v1/vscode/token";
  const request = new Request(url + "/models");
  const { catalog } = JSON.parse(readFileSync(new URL("./catalog.json", import.meta.url)));
  const out = {},
    profiles = [],
    indexes = new Map();
  for (const [prefix, p] of Object.entries(catalog)) {
    for (const model of p.models) {
      if (model.type !== "chat") continue;
      const base = {
        id: model.id,
        root: model.id.startsWith(prefix + "/") ? model.id.slice(prefix.length + 1) : model.id,
        owned_by: p.id,
      };
      const tiers = expandVscodeServiceTierModels([base]);
      const caps = getResolvedModelCapabilities(base.id, { persistedOverrides: false });
      const grouped = tiers.map((m) => {
        const {
          root,
          owned_by,
          name,
          id,
          url: target,
          family,
          configurationSchema,
          ...metadata
        } = enrichModelForVscode(m, request);
        const key = JSON.stringify(metadata);
        if (!indexes.has(key)) {
          indexes.set(key, profiles.length);
          profiles.push(metadata);
        }
        return {
          id,
          name,
          family,
          profile: indexes.get(key),
          endpoint: target?.slice(url.length),
          group: getVscodeModelGroupingKey(m),
        };
      });
      const raw = expandVscodeRawModels(tiers).map((m) => {
        const { id, name } = enrichModelForVscode(m, request, { preserveNativeId: true });
        return { id, name };
      });
      out[base.id] = { grouped, raw, vision: caps.supportsVision, reasoning: caps.reasoning };
    }
  }
  const path = new URL("./editor-catalog.json", import.meta.url);
  const text = JSON.stringify({ profiles, models: out }) + "\n";
  if (process.argv.includes("--check")) {
    if (readFileSync(path, "utf8") !== text) throw Error("Regenerate the editor catalog");
  } else writeFileSync(path, text);
} finally {
  rmSync(dir, { recursive: true, force: true });
}
