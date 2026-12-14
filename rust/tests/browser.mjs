// UI smoke test. Build target/dashboard and the debug executable first.
import assert from "node:assert/strict";
import { checkAccessPages } from "../../tests/integration/rust-access-ui.mjs";
import { seedHistory, checkHistoryPage } from "./conversation-ui.mjs";
import { writeFile } from "node:fs/promises";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm, readdir, mkdir, realpath } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DatabaseSync } from "node:sqlite";
import { chromium } from "@playwright/test";
import { randomBytes } from "node:crypto";

const dir = await realpath(await mkdtemp(join(tmpdir(), "omni-ui-")));
const child = spawn(process.env.RUST_BINARY || "target/debug/omniroute", ["--server"], {
  stdio: ["ignore", "pipe", "inherit"],
  env: {
    DATA_DIR: dir,
    HOME: dir,
    ARENA_ELO_SYNC_ENABLED: "false",
    OPENROUTER_PROVIDER_STATS_ENABLED: "false",
    OMNIROUTE_OPENROUTER_STATS_URL: "http://127.0.0.1:1",
    API_PORT: "0",
    PATH: process.env.PATH,
  },
});
const finished = once(child, "exit");
let browser;
try {
  const output = await Promise.race([
    once(child.stdout, "data"),
    finished.then(() => {
      throw Error("Server exited");
    }),
  ]);
  const baseURL = new URL(output[0].toString().trim().split(" ")[1]).origin;
  browser = await chromium.launch({
    channel: process.env.CHROME_CHANNEL || "chrome",
    headless: true,
  });
  const page = await browser.newPage({ baseURL });
  const failures = new Set();
  const report = { paths: [], errors: [], httpErrors: [] };
  const fail = (message) => {
    failures.add(message);
    if (!report.errors.includes(message)) report.errors.push(message);
  };
  await page.route(/^https?:\/\//, (route) => {
    const url = new URL(route.request().url());
    if (url.origin === baseURL) return route.continue();
    if (url.pathname.includes("monaco-editor")) fail("External editor dependency " + url.hostname);
    return route.abort();
  });
  page.on("pageerror", (e) => fail(new URL(page.url()).pathname + " " + e.message));
  page.on("response", (r) => {
    const url = new URL(r.url());
    if (url.origin === baseURL && r.status() >= 400) {
      const key = r.status() + " " + r.request().method() + " " + url.pathname;
      if (!failures.has(key)) report.httpErrors.push(key);
      failures.add(key);
    }
  });
  await page.goto("/");
  await page.waitForURL("**/dashboard/onboarding");
  await page
    .locator("#root")
    .filter({ hasText: /OmniRoute/i })
    .waitFor({ timeout: 8000 });
  const password = randomBytes(16).toString("hex");
  const post = await page.request.post("/api/settings/require-login", {
    data: { password, requireLogin: true },
  });
  assert.equal(post.status(), 200);
  assert.equal(
    (await page.request.patch("/api/settings", { data: { setupComplete: true } })).status(),
    200
  );
  await import("tsx/esm");
  const { generateHotpCode, totpCounter } = await import("../../src/lib/auth/totp.ts");
  const setup = await page.request.post("/api/auth/mfa/setup", { data: { password } });
  assert.equal(setup.status(), 200);
  const { secret } = await setup.json();
  const enrolled = await page.request.post("/api/auth/mfa/enable", {
    data: { password, secret, code: generateHotpCode(secret, totpCounter()) },
  });
  assert.equal(enrolled.status(), 200);
  const { backupCodes } = await enrolled.json();
  await page.request.post("/api/auth/logout", { data: {} });
  await page.goto("/login");
  await page.locator("input[type=password]").fill(password);
  await page.locator("button[type=submit]").click();
  await page.locator('input[autocomplete="one-time-code"]').fill(backupCodes[0], { timeout: 8000 });
  const pending = await page.request.get("/api/auth/status");
  assert.equal((await pending.json()).authenticated, false);
  await page.locator("button[type=submit]").click();
  await page.waitForURL("**/dashboard**");
  const factor = await page.request.get("/api/auth/mfa/status");
  assert.equal((await factor.json()).backupCodesRemaining, 9);
  console.log("Dashboard sign-in with password and one-time recovery code passed");
  const db = new DatabaseSync(join(dir, "storage.sqlite"));
  try {
    seedHistory(db);
    db.prepare(
      "INSERT INTO cloud_agent_tasks(id,provider_id,status,prompt,source,activities) VALUES('cloud-ui','jules','cancelled','Cloud task fixture',?,?)"
    ).run(
      JSON.stringify({ repoName: "sample", repoUrl: "https://example.org/local/sample" }),
      JSON.stringify([
        {
          id: "activity",
          type: "message",
          content: "Cloud activity fixture",
          timestamp: new Date().toISOString(),
        },
      ])
    );
    db.exec(
      "INSERT INTO a2a_tasks(id,state,skill_id) VALUES('ui-cancel','working','smart-routing'), ('ui-legacy','canceled','smart-routing')"
    );
  } finally {
    db.close();
  }
  await page.goto("/dashboard/endpoint");
  await page.getByRole("tab", { name: "A2A", exact: true }).click({ timeout: 6000 });
  const taskRow = page.locator("tbody tr").filter({ hasText: "ui-cancel" });
  const cancel = taskRow.locator("button").last();
  await cancel.waitFor({ timeout: 5000 });
  assert(await cancel.isEnabled());
  await cancel.click();
  await page.getByRole("alertdialog").getByRole("button").last().click({ timeout: 5000 });
  const filter = page.locator('select:has(option[value="cancelled"])');
  await filter.selectOption("cancelled");
  const caption = await filter.locator("option:checked").innerText();
  for (const id of ["ui-cancel", "ui-legacy"]) {
    const row = page.locator("tbody tr").filter({ hasText: id });
    await row.locator("td").nth(2).getByText(caption, { exact: true }).waitFor({ timeout: 5000 });
    assert(await row.locator("button").last().isDisabled());
  }
  await page
    .locator("p")
    .filter({ hasText: new RegExp("^" + caption + "$", "i") })
    .locator("..")
    .getByText("2", { exact: true })
    .waitFor({ timeout: 5000 });
  console.log("A2A dashboard cancellation, legacy state, filter and counts passed");
  // The provider slug "openai" is not an API-key or combo ID. Verify both
  // missing records and actual detail pages against the disposable database.
  async function createFixture(path, data) {
    assert.equal((await page.request.get(path + "/openai")).status(), 404);
    const res = await page.request.post(path, { data });
    assert(res.ok(), path + " creation failed with " + res.status());
    const { id } = await res.json();
    assert(id);
    assert.equal((await page.request.get(path + "/" + id)).status(), 200);
    return id;
  }
  const comboId = await createFixture("/api/combos", {
    name: "browser-combo",
    models: ["openai/gpt-4o"],
  });
  const keyId = await createFixture("/api/keys", { name: "browser-key" });
  await page.goto("/dashboard/api-manager");
  const newTemplate = page.getByRole("button", { name: /New Template/i });
  await newTemplate.first().click({ timeout: 6000 });
  await page
    .getByLabel("Template Name", { exact: false })
    .first()
    .fill("Browser template", { timeout: 5000 });
  const saved = page.waitForResponse(
    (r) => r.url().endsWith("/api/key-templates") && r.request().method() === "POST",
    { timeout: 6000 }
  );
  await page
    .getByRole("dialog")
    .getByRole("button", { name: /New Template/i })
    .click({ timeout: 5000 });
  assert.equal((await saved).status(), 201);
  await page.reload();
  await page.getByText("Browser template", { exact: true }).first().waitFor({ timeout: 6000 });
  console.log("API manager template creation and reload passed");
  await checkAccessPages(page);
  // Use a real, disabled plugin with a local config schema for the dynamic page.
  const source = join(dir, ".omniroute/plugin-sources/fixture");
  await mkdir(source, { recursive: true });
  await writeFile(
    join(source, "plugin.json"),
    JSON.stringify({
      name: "fixture",
      version: "1.0.0",
      configSchema: { limit: { type: "number", min: 1, max: 5 } },
    })
  );
  await writeFile(join(source, "index.js"), "");
  const plugin = await page.request.post("/api/plugins", { data: { path: source } });
  assert.equal(plugin.status(), 201, await plugin.text());
  const root = "src/app/(dashboard)/dashboard";
  const unavailable = [
    "tools/agent-bridge",
    "tools/traffic-inspector",
    "system/mitm-proxy",
    "discovery",
  ];
  for (const path of unavailable) {
    const url = "/dashboard/" + path;
    const res = await page.request.get(url, { maxRedirects: 0 });
    assert.equal(res.status(), 307, url);
    assert.equal(res.headers().location, "/dashboard", url);
    assert.equal(await page.locator('a[href="' + url + '"]').count(), 0, url);
  }
  for (const path of [
    "/api/tools/agent-bridge/state",
    "/api/tools/traffic-inspector/capture-modes",
    "/api/settings/mitm",
  ]) {
    assert.equal((await page.request.get(path)).status(), 404, path);
  }
  const paths = (await readdir(root, { recursive: true }))
    .filter((p) => p === "page.tsx" || p.endsWith("/page.tsx"))
    .filter((p) => !unavailable.some((path) => p === path + "/page.tsx"))
    .map((p) =>
      p
        .slice(0, -8)
        .replace(/\/$/, "")
        .replace("cli-code/[id]", "cli-code/claude")
        .replace("cli-agents/[id]", "cli-agents/openclaw")
        .replace("[kind]", "embedding")
        .replace("combos/[id]", "combos/" + comboId)
        .replace("api-manager/[id]", "api-manager/" + keyId)
        .replace("[id]", "openai")
        .replace("[name]", "fixture")
    );
  for (const path of paths) {
    const url = "/dashboard" + (path ? "/" + path : "");
    report.paths.push(url);
    const params =
      path === "translator" ? "?advanced=rawjson" : path === "playground" ? "?tab=api" : "";
    try {
      await page.goto(url + params, { waitUntil: "domcontentloaded", timeout: 15000 });
      await page.locator("#root > *").first().waitFor({ timeout: 6000 });
      await checkHistoryPage(page, path);
      if (path === "cloud-agents") {
        await page.getByText("Cloud task fixture", { exact: true }).click({ timeout: 6000 });
        await page.getByText("Cloud activity fixture").waitFor({ timeout: 6000 });
      }
      if (path === "context/rtk") {
        const catalog = page.getByRole("button", { name: /Filter Catalog/i });
        await catalog.waitFor({ timeout: 6000 });
        if ((await catalog.getAttribute("aria-expanded")) !== "true") {
          await catalog.click({ timeout: 5000 });
        }
        const git = page.getByRole("checkbox", { name: "Git Status", exact: true });
        await git.waitFor({ timeout: 6000 });
        assert(await git.isChecked());
        await page.getByRole("radio", { name: "Advanced", exact: true }).click({ timeout: 5000 });
        await page
          .getByLabel("Filter Testing", { exact: true })
          .fill(
            "$ git status\nOn branch main\nChanges not staged for commit:\n  (use git add)\n  modified: file.rs",
            { timeout: 6000 }
          );
        const [res] = await Promise.all([
          page.waitForResponse(
            (r) => r.url().endsWith("/api/context/rtk/test") && r.request().method() === "POST",
            { timeout: 15000 }
          ),
          page.getByRole("button", { name: /^Run$/i }).click({ timeout: 5000 }),
        ]);
        assert.equal(res.status(), 200);
        const preview = await res.json();
        assert.equal(preview.detection.type, "git-status");
        assert.equal(preview.compressed, true);
        await page
          .locator("pre")
          .filter({ hasText: "git-status:keep" })
          .first()
          .waitFor({ timeout: 6000 });
        console.log("RTK filter catalog and advanced Git Status preview passed");
      }
      if (path === "analytics/combo-health") {
        const title = page.getByRole("heading", { name: "browser-combo", exact: true });
        await title.waitFor({ timeout: 6000 });
        const [res] = await Promise.all([
          page.waitForResponse(
            (r) => {
              const request = new URL(r.url());
              return (
                request.pathname === "/api/usage/combo-health-dashboard" &&
                request.searchParams.get("range") === "1h"
              );
            },
            { timeout: 6000 }
          ),
          page.getByRole("radio", { name: "1h", exact: true }).click({ timeout: 5000 }),
        ]);
        assert.equal(res.status(), 200);
        const data = await res.json();
        assert.deepEqual(data.errors, {});
        for (const name of ["health", "forecast", "autopilot", "scoring"]) {
          assert.equal(data[name].timeRange, "1h");
          assert(
            data[name].combos.some((c) => c.comboId === comboId),
            name
          );
        }
        await title.waitFor({ timeout: 6000 });
        console.log("Combo health dashboard rendered all reports after switching to 1h");
      }
      if (["translator", "playground"].includes(path)) {
        await page.locator(".monaco-editor .view-lines").first().waitFor({ timeout: 10000 });
      }
      await page.waitForTimeout(450);
      const text = await page.locator("body").innerText();
      if (!text || text.includes("Invalid Date") || text.includes("Page not found"))
        fail(url + " invalid body");
    } catch (err) {
      fail(url + " " + err.message.split("\n")[0]);
    }
  }
  await writeFile("target/browser-report.json", JSON.stringify(report, null, 2) + "\n");
  console.log({
    paths: paths.length,
    pageErrors: report.errors.length,
    httpErrors: report.httpErrors.length,
  });
  assert.deepEqual([...failures], []);
  console.log("Onboarding, login and " + paths.length + " dashboard paths passed");
} finally {
  await browser?.close();
  child.kill("SIGTERM");
  await finished;
  await rm(dir, { recursive: true, force: true });
}
