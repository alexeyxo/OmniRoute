// Validate downloads in memory only. Never extract paths from a downloaded tar.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
export async function storageChecks({
  base,
  cookie,
  api,
  get,
  post,
  put,
  checks,
  test,
  group,
  observations,
  native,
}) {
  const root = base + "/api/db-backups";
  async function download(name, fields) {
    const res = await fetch(root + "/" + name, {
      headers: { cookie },
      signal: AbortSignal.timeout(12000),
    });
    const data = Buffer.from(await res.arrayBuffer());
    checks.push({ action: "GET /api/db-backups/" + name, status: res.status, fields });
    test(
      res.status === 200 && res.headers.get("content-disposition")?.includes("attachment"),
      name + " attachment " + res.status
    );
    return data;
  }
  await group("full archive", async () => {
    const data = await download("exportAll", ["gzip", "manifest", "summaries"]);
    const tar = (...args) =>
      execFileSync("tar", args, {
        input: data,
        stdio: ["pipe", "pipe", "ignore"],
        maxBuffer: 16 * 1024 * 1024,
      });
    const names = tar("-tzf", "-").toString().trim().split("\n");
    for (const file of ["providers", "settings", "api-keys", "combos", "metadata"]) {
      const path = names.find((name) => name.endsWith("/" + file + ".json"));
      assert(path);
      const row = JSON.parse(tar("-xzOf", "-", path));
      if (file === "metadata") test(row.format === "omniroute-full-backup-v1", "backup version");
      if (file === "providers")
        test(
          row.length === 1 && row.every((p) => !("apiKey" in p || "api_key" in p)),
          "providers summary"
        );
      if (file === "api-keys" || file === "combos") test(Array.isArray(row), file + " array");
    }
    const path = names.find((n) => n.endsWith("/storage.sqlite"));
    observations.archiveHasDatabase = Boolean(
      path && tar("-xzOf", "-", path).subarray(0, 16).toString() === "SQLite format 3\0"
    );
    if (native) test(observations.archiveHasDatabase, "archive storage.sqlite");
  });
  await group("backup restore", async () => {
    const created = await put("db-backups", {}, { created: true });
    test(Boolean(created.filename), "backup filename");
    const id = created.filename;
    let complete = false;
    for (let n = 0; n < 50; n++) {
      const list = await (await fetch(root, { headers: { cookie } })).json();
      if (
        list.backups?.some(
          (item) => item.id === id && item.size > 4096 && item.connectionCount === 1
        )
      ) {
        complete = true;
        break;
      }
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    test(complete, "database snapshot ready");
    await api("PATCH", "settings", { usageTokenBuffer: 99 });
    await get("settings", { usageTokenBuffer: 99 });
    await post(
      "db-backups",
      { backupId: id },
      { restored: true, backupId: id, connectionCount: 1, nodeCount: 1 }
    );
    for (let i = 0; i < 60; i++) {
      const value = await (
        await fetch(base + "/api/settings", {
          headers: { cookie },
          signal: AbortSignal.timeout(2000),
        })
      ).json();
      if (value.usageTokenBuffer === 42) break;
      if (native) test(false, "settings stale after restore");
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    await get("settings", { usageTokenBuffer: 42 });
  });
  await group("file import", async () => {
    const data = await download("export", ["sqlite"]);
    assert.equal(data.subarray(0, 16).toString(), "SQLite format 3\0");
    const body = new FormData();
    body.append("file", new Blob([data]), "fixture.sqlite");
    const res = await fetch(root + "/import", {
      method: "POST",
      headers: { cookie },
      body,
      signal: AbortSignal.timeout(12000),
    });
    const v = await res.json();
    checks.push({
      action: "POST /api/db-backups/import",
      status: res.status,
      fields: ["imported", "filename", "connectionCount", "nodeCount"],
    });
    test(
      res.status === 200 &&
        v.imported === true &&
        v.filename === "fixture.sqlite" &&
        v.connectionCount === 1 &&
        v.nodeCount === 1,
      "sqlite import " + res.status
    );
    await get("settings", { usageTokenBuffer: 42 });
  });
  await group("settings import", async () => {
    await post(
      "settings/import-json",
      { settings: { usageTokenBuffer: 123, requireLogin: false } },
      { success: true }
    );
    await get("settings/require-login", { requireLogin: true });
    await get("settings", { usageTokenBuffer: 123 });
  });
}
