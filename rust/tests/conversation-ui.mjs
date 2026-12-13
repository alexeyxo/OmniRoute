import assert from "node:assert/strict";
import { createHmac } from "node:crypto";

export function seedHistory(db) {
  const hash = (s) =>
    createHmac("sha256", "omniroute-conversation-fingerprint-v1").update(s).digest("hex");
  const messages = [
    { role: "user", content: "Native question fixture" },
    { role: "assistant", content: "Native answer fixture" },
  ];
  const now = new Date().toISOString();
  db.exec("PRAGMA busy_timeout = 5000");
  db.exec(
    "INSERT INTO discovery_results(id,provider_id,method,status,models) VALUES(5,'local-finding','public_api','verified','[\"model-on-disk\"]')"
  );
  db.prepare(
    "INSERT INTO agentic_conversations (id,fingerprint_hash,last_message_count,last_messages_hash,turn_count,first_seen_at,last_seen_at) VALUES ('ui-conv','fixture',0,'',1,?,?)"
  ).run(now, now);
  db.prepare(
    "INSERT INTO call_logs(id,timestamp,model,provider,status,session_tag,correlation_id) VALUES('history-call',?,'ui-history-model','local',200,'ui-conv','ui-correlation')"
  ).run(now);
  db.prepare(
    "INSERT INTO request_detail_logs(id,timestamp,call_log_id,client_request) VALUES('ui-detail',?,'history-call',?)"
  ).run(now, JSON.stringify({ messages }));
  let parent = null;
  for (const { role, content } of messages) {
    const digest = hash(role + " " + content);
    const id = hash((parent ?? "ui-conv") + " " + digest);
    db.prepare(
      "INSERT INTO conversation_turn_nodes(id,conversation_id,parent_id,role,content_hash,last_correlation_id,first_seen_at,last_seen_at) VALUES(?,'ui-conv',?,?,?,'ui-correlation',?,?)"
    ).run(id, parent, role, digest, now, now);
    parent = id;
  }
}

export async function checkHistoryPage(page, path) {
  const timeout = 6000;
  if (path === "discovery") {
    const row = page.locator("tbody tr").filter({ hasText: "local-finding" });
    await row.getByText(/model-on-disk/).waitFor({ timeout });
    await row.getByRole("button").last().click({ timeout });
    const deleted = page.waitForResponse(
      (r) =>
        new URL(r.url()).pathname === "/api/discovery/results/5" &&
        r.request().method() === "DELETE",
      { timeout }
    );
    await Promise.all([
      deleted.then((r) => assert.equal(r.status(), 200)),
      page.getByRole("alertdialog").getByRole("button").last().click({ timeout }),
    ]);
    await row.waitFor({ state: "detached", timeout });
    console.log("Discovery dashboard rendered and deleted the saved finding");
  }
  if (path === "conversations") {
    await page
      .locator("tbody tr")
      .getByText("ui-history-model", { exact: true })
      .click({ timeout });
    await page.getByText("Native question fixture", { exact: true }).first().waitFor({ timeout });
    await page.getByText("Native answer fixture", { exact: true }).first().waitFor({ timeout });
    console.log("Conversation dashboard opened the modal and rendered both turns");
  }
}
