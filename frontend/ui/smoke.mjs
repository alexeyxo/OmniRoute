// Exercise built SPA chunks and client routing against a disposable container.
import assert from "node:assert/strict";
import { chromium } from "playwright-core";

const base = "http://127.0.0.1:" + process.env.OMNIROUTE_PORT;
const browser = await chromium.launch({ channel: "chrome", headless: true });
try {
  const page = await browser.newPage();
  page.setDefaultTimeout(12000);
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  page.on("response", (r) => {
    if (r.status() >= 400 && ["script", "stylesheet"].includes(r.request().resourceType()))
      errors.push(r.url());
  });
  await page.route("**/*", (route) =>
    route
      .request()
      .url()
      .startsWith(base + "/")
      ? route.continue()
      : route.abort(),
  );
  await page.goto(base + "/dashboard");
  await page.waitForURL(base + "/login");
  await page.locator('input[type="password"]').first().waitFor();
  const login = await page.request.post(base + "/api/auth/login", {
    data: { password: process.env.INITIAL_PASSWORD },
  });
  assert.equal(login.status(), 200);
  for (const path of ["/dashboard/settings/general", "/dashboard/providers", "/dashboard"]) {
    await page.goto(base + path);
    await page.locator("#root a[href^='/dashboard']").first().waitFor({ state: "attached" });
    assert.equal(new URL(page.url()).pathname, path);
    assert(!/Page not found|Settings unavailable/.test(await page.locator("body").innerText()));
    assert.deepEqual(errors, []);
  }
  // Real clicks must preserve the shell while the next page is loading.
  const documents = [];
  page.on("request", (request) => {
    if (request.isNavigationRequest() && request.frame() === page.mainFrame()) {
      documents.push(request.url());
    }
  });
  const shell = await page.locator("#main-content").elementHandle();
  const link = (path) => page.locator(`a[href="${path}"]:visible`).first();
  const navigate = async (path) => {
    await link(path).click();
    await page.waitForURL(base + path);
    assert(await shell.evaluate((node) => node.isConnected));
  };
  let resume;
  const gate = new Promise((resolve) => {
    resume = resolve;
  });
  await page.route(
    "**/api/auth/status",
    async (route) => {
      await gate;
      await route.continue().catch(() => {});
    },
    { times: 1 },
  );
  const checking = page.waitForRequest("**/api/auth/status");
  await link("/dashboard/models").click();
  await checking;
  assert(await shell.evaluate((node) => node.isConnected && node.innerText.length > 0));
  await navigate("/dashboard/providers");
  resume();
  await page
    .getByRole("button", { name: /Provider Onboarding Wizard/i })
    .first()
    .click();
  await page.waitForURL(base + "/dashboard/providers/new");
  await page
    .getByRole("heading", { name: /Provider Onboarding Wizard/i })
    .first()
    .waitFor();
  await page.goBack();
  await page.waitForURL(base + "/dashboard/providers");
  await page
    .getByRole("button", { name: /Provider Onboarding Wizard/i })
    .first()
    .waitFor();
  await page.goForward();
  await page.waitForURL(base + "/dashboard/providers/new");
  await page
    .getByRole("heading", { name: /Provider Onboarding Wizard/i })
    .first()
    .waitFor();
  await navigate("/dashboard/providers/services");
  const mux = page.getByRole("tab", { name: /Mux/i }).first();
  await mux.click();
  await page.waitForURL(base + "/dashboard/providers/services?tab=mux");
  await page.goBack();
  await page.waitForURL(base + "/dashboard/providers/services");
  await page.waitForSelector('[role="tab"][aria-selected="true"]' + ':has-text("CLIProxyAPI")');
  assert.equal(await mux.getAttribute("aria-selected"), "false");
  await navigate("/dashboard");
  assert.deepEqual(documents, []);
  assert.deepEqual(errors, []);
  await page.context().clearCookies();
  await link("/dashboard/models").click();
  await page.waitForURL(base + "/login");
  await page.locator('input[type="password"]').first().waitFor();
  assert.deepEqual(errors, []);
  console.log("Dashboard routing, persistent shell, history and session expiry verified");
} finally {
  await browser.close();
}
