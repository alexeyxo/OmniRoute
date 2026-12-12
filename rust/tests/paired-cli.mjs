// Only called by compare-backends with fresh, separate HOME and DATA_DIR.
import assert from "node:assert/strict";
import { join } from "node:path";
import { readFileSync } from "node:fs";
export async function cliChecks({ api, get, post, put, base, home, group, test }) {
  assert(home && home !== process.env.HOME);
  const body = { baseUrl: base, apiKey: "test-only", model: "bench/synthetic" };
  for (const name of ["claude", "cline", "codex", "droid", "kilo", "openclaw"]) {
    await group("cli-" + name, async () => {
      const p = "cli-tools/" + name + "-settings";
      const config =
        name === "claude"
          ? { env: { ANTHROPIC_BASE_URL: base, ANTHROPIC_MODEL: body.model } }
          : body;
      await post(p, config, { success: true });
      await get(p, { hasOmniRoute: true });
      if (name === "codex") {
        const route = "cli-tools/codex-profiles";
        const { profileId } = await post(route, { name: "local" }, { success: true });
        test(Boolean(profileId), "missing profile id");
        await get(route, { "profiles.0.name": "local", "profiles.0.model": body.model });
        for (const contextWindow of [32768, null]) {
          await api("PATCH", route, { profileId, contextWindow }, { success: true, contextWindow });
          await get(route, { "profiles.0.contextWindow": contextWindow });
        }
        await post(p, { ...config, model: "bench/other" }, { success: true });
        await put(route, { profileId }, { success: true, profileId });
        await api("DELETE", route, { profileId }, { success: true });
        await get(route, { profiles: [] });
      }
      if (name === "claude") {
        const route = "cli-tools/backups";
        await post(
          p,
          { env: { ...config.env, ANTHROPIC_MODEL: "bench/other" } },
          { success: true }
        );
        const { backups } = await get(route + "?tool=claude", { tool: "claude" });
        const backupId = backups[0].id;
        await post(route, { tool: name, backupId }, { success: true });
        await get(p, { "settings.env.ANTHROPIC_MODEL": body.model });
        await api("DELETE", route, { tool: name, backupId }, { success: true });
        const remaining = await get(route + "?tool=claude");
        test(!remaining.backups.some((b) => b.id === backupId), "snapshot remained");
      }
      await api("DELETE", p, undefined, { success: true });
      await get(p, { hasOmniRoute: false });
    });
  }
  for (const [name, file] of [
    ["continue", ".continue/config.json"],
    ["opencode", ".config/opencode/opencode.json"],
  ]) {
    await group(name, async () => {
      await post(
        "cli-tools/guide-settings/" + name,
        body,
        { success: true },
        "/api/cli-tools/guide-settings/[toolId]"
      );
      const data = JSON.parse(readFileSync(join(home, file), "utf8"));
      test(JSON.stringify(data).includes(body.model), name + " model");
    });
  }
}
