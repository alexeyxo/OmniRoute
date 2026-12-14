import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const TEST_DATA_DIR = fs.mkdtempSync(path.join(os.tmpdir(), "omniroute-proxy-v1-"));
process.env.DATA_DIR = TEST_DATA_DIR;

const core = await import("../../src/lib/db/core.ts");
delete process.env.INITIAL_PASSWORD;
test.after(() => {
  core.resetDbInstance();
  fs.rmSync(TEST_DATA_DIR, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
});

test("legacy proxy responses mask passwords and a masked edit preserves the stored value", async () => {
  const route = await import("../../src/app/api/settings/proxy/route.ts");
  const settings = await import("../../src/lib/db/settings.ts");
  const url = "http://localhost/api/settings/proxy";
  const write = async (password: string) => {
    const result = await route.PUT(
      new Request(url, {
        method: "PUT",
        body: JSON.stringify({
          level: "provider",
          id: "fixture",
          proxy: { host: "127.0.0.1", port: 3128, password },
        }),
      })
    );
    assert.equal(result.status, 200);
    assert.equal((await result.json()).providers.fixture.password, "***");
  };
  await write("fixture-value");
  await write("***");
  const stored = await settings.getProxyForLevel("provider", "fixture");
  assert.ok(stored && typeof stored === "object");
  assert.equal(stored.password, "fixture-value");
  const read = await route.GET(new Request(url + "?level=provider&id=fixture"));
  assert.equal((await read.json()).proxy.password, "***");
});
