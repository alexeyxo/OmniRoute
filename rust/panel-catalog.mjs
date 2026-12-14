// Build-time inventories from the upstream registries. No credentials, user files or network.
import { mkdtempSync, rmSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import assert from "node:assert/strict";
const home = mkdtempSync(join(tmpdir(), "panel-catalog-"));
Object.assign(process.env, {
  HOME: home,
  DATA_DIR: home,
  CLI_CONFIG_HOME: home,
  CORS_ALLOWED_ORIGINS: "",
  CORS_ALLOW_ALL: "false",
  DISABLE_SQLITE_AUTO_BACKUP: "true",
  ARENA_ELO_SYNC_ENABLED: "false",
});
globalThis.fetch = async () => {
  throw Error("offline catalog");
};
try {
  const { buildWebSessionContract } = await import("../src/lib/providers/webSessionContract.ts");
  const { getEligibleFreeOnboardingProviders } =
    await import("../src/lib/providers/freeOnboarding.ts");
  const { registerDefaultGuardrails } = await import("../src/lib/guardrails/registry.ts");
  const { PII_BUILTIN_TYPES } = await import("../src/shared/constants/piiTypes.ts");
  const { listMarketplacePlugins } = await import("../src/lib/plugins/marketplace.ts");
  const { getCliTool, listCliTools, CLI_TOOLS } =
    await import("../src/shared/constants/cliTools.ts");
  const { CLI_TOOL_IDS, getCliPrimaryConfigPath, getCliToolCommandCandidates } =
    await import("../src/shared/services/cliRuntime.ts");
  const tools = [
    ...new Set([...listCliTools().map((t) => t.id), ...CLI_TOOL_IDS, ...Object.keys(CLI_TOOLS)]),
  ].map((id) => {
    const full = getCliPrimaryConfigPath(id) || "";
    return {
      id,
      name:
        { claude: "Claude Code", codex: "Codex CLI", openclaw: "OpenClaw" }[id] ||
        getCliTool(id)?.name ||
        id,
      commands: getCliToolCommandCandidates(id),
      file: full.startsWith(home + "/") ? full.slice(home.length + 1) : "",
      batch: Object.hasOwn(CLI_TOOLS, id),
    };
  });
  await (await import("../src/lib/db/settings.ts")).updateSettings({ requireLogin: false });
  const inventory = await (
    await import("../src/app/api/settings/authz-inventory/route.ts")
  ).GET(new Request("http://localhost/api/settings/authz-inventory"));
  assert.equal(inventory.status, 200);
  const trae = await (
    await import("../src/app/api/oauth/trae/import/route.ts")
  ).GET(new Request("http://localhost/api/oauth/trae/import"));
  assert.equal(trae.status, 200);
  const { processCopilotChat } = await import("../src/lib/copilot/engine.ts");
  const copilot = {};
  for (const term of [
    "help",
    "architecture",
    "routing",
    "provider",
    "debug",
    "codebase",
    "unknown",
  ]) {
    copilot[term] = (
      await processCopilotChat({ messages: [{ role: "user", content: term }] })
    ).message;
  }
  const catalog = {
    copilot,
    quotaProviders: (await import("../src/shared/constants/providers.ts"))
      .USAGE_SUPPORTED_PROVIDERS,
    trae: await trae.json(),
    upscale: await (await (await import("../src/app/api/v1/images/upscale/route.ts")).GET()).json(),
    prompt: (await import("../src/lib/playground/promptImprover.ts")).META_SYSTEM_PROMPT,
    tools,
    inventory: await inventory.json(),
    docs: await (await import("../src/app/api/docs/route.ts")).GET().text(),
    web: buildWebSessionContract(),
    free: getEligibleFreeOnboardingProviders(),
    guardrails: registerDefaultGuardrails()
      .list()
      .map(({ name, enabled, priority }) => ({ name, enabled, priority })),
    pii: PII_BUILTIN_TYPES,
    marketplace: await listMarketplacePlugins(),
  };
  const path = new URL("./schema/panel.json", import.meta.url);
  const snapshot = JSON.stringify(catalog, null, 2) + "\n";
  if (process.argv.includes("--check")) assert.equal(snapshot, readFileSync(path, "utf8"));
  else writeFileSync(path, snapshot);
} finally {
  (await import("../src/lib/db/core.ts")).closeDbInstance();
  rmSync(home, { recursive: true, force: true });
}
