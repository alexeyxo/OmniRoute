// Exercise built SPA chunks and client routing against a disposable container.
import assert from "node:assert/strict";
import { chromium } from "playwright-core";

const base = "http://127.0.0.1:" + process.env.OMNIROUTE_PORT;
const browser = await chromium.launch({ channel: "chrome", headless: true });
try {
  const page = await browser.newPage();
  const errors = [];
  page.on("pageerror", e => errors.push(e.message));
  page.on("response", r => {
    if (r.status() >= 400 && ["script", "stylesheet"].includes(r.request().resourceType()))
      errors.push(r.url());
  });
  await page.route("**/*", route => route.request().url().startsWith(base + "/")
    ? route.continue() : route.abort());
  await page.goto(base + "/dashboard");
  await page.waitForURL(base + "/login");
  await page.locator('input[type="password"]').first().waitFor();
  const login = await page.request.post(base + "/api/auth/login", {
    data: { password: process.env.INITIAL_PASSWORD },
  });
  assert.equal(login.status(), 200);
  for (const path of ["/dashboard", "/dashboard/providers", "/dashboard/settings/general"]) {
    await page.goto(base + path);
    await page.locator("#root a[href^='/dashboard']").first().waitFor({state:"attached"});
    assert.equal(new URL(page.url()).pathname, path);
    assert(!/Page not found|Settings unavailable/.test(await page.locator("body").innerText()));
    assert.deepEqual(errors, []);
  }
  console.log("Dashboard navigation verified");
} finally {
  await browser.close();
}
