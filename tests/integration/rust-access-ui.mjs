import assert from "node:assert/strict";

export async function checkAccessPages(page) {
  const timeout = 8000;
  const navigation = { waitUntil: "domcontentloaded", timeout: 15000 };
  const button = (name) => page.getByRole("button", { name, exact: true });
  const click = async (name) => button(name).click({ timeout });
  async function change(route, method, trigger) {
    const [res] = await Promise.all([
      page.waitForResponse(
        (r) => new URL(r.url()).pathname.startsWith(route) && r.request().method() === method,
        { timeout }
      ),
      trigger(),
    ]);
    assert.equal(res.status(), 200, method + " " + route);
    if (method !== "POST") return;
    return res.json();
  }
  const confirm = () =>
    page
      .locator('[role="alertdialog"],[role="dialog"]')
      .last()
      .getByRole("button")
      .last()
      .click({ timeout });
  await page.goto("/dashboard/settings/access-tokens", navigation);
  await page.getByPlaceholder("Name (e.g. laptop)").fill("browser-cli", { timeout });
  const cli = await change("/api/cli/tokens", "POST", () => click("Create"));
  assert.ok(cli.token?.startsWith("oma_live_"));
  await click("Dismiss");
  await page.reload(navigation);
  const row = page.locator("tr").filter({ hasText: "browser-cli" });
  await row.getByRole("button", { name: "Revoke" }).click({ timeout });
  await change("/api/cli/tokens/", "DELETE", confirm);
  await row.getByText("revoked", { exact: true }).waitFor({ timeout });
  console.log("CLI token creation, reload and revocation passed");
  await page.goto("/dashboard/relay", navigation);
  await click("New Relay Token");
  await page.getByPlaceholder("my-api-relay").fill("browser-relay", { timeout });
  const relay = await change("/api/relay/tokens", "POST", () => click("Create Token"));
  assert.ok(relay.rawToken?.startsWith("relay_"));
  await click("Dismiss");
  await page.reload(navigation);
  await change("/api/relay/tokens/", "PATCH", () => click("Disable"));
  await button("Enable").waitFor({ timeout });
  await click("Delete");
  await change("/api/relay/tokens/", "DELETE", confirm);
  await page
    .getByText("No relay tokens configured. Create one to get started.", { exact: true })
    .waitFor({ timeout });
  console.log("Relay token creation, reload, disable and removal passed");
}
