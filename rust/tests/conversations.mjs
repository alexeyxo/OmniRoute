import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
import assert from "node:assert/strict";

export async function checkConversations({ api, base, cookie, dbs }) {
  // Large histories should not require a full scan for an unseen prompt
  // or a temporary sort of every conversation sharing the same fingerprint.
  const plan = (sql, ...params) =>
    dbs[0]
      .prepare("EXPLAIN QUERY PLAN " + sql)
      .all(...params)
      .map((row) => row.detail)
      .join("\n");
  const probe = plan(
    "SELECT conversation_id FROM conversation_turn_nodes WHERE content_hash IN (?,?,?) LIMIT 4",
    "first",
    "middle",
    "last"
  );
  assert.match(probe, /SEARCH .*native_turn_hash/);
  const recent = plan(
    "SELECT id,last_seen_at FROM agentic_conversations WHERE fingerprint_hash=? ORDER BY last_seen_at DESC LIMIT 500",
    "fixture"
  );
  assert.match(recent, /SEARCH .*native_recent_conversations/);
  assert.doesNotMatch(recent, /TEMP B-TREE/);
  const root = "conversations";
  const list = await import("../../src/app/api/conversations/route.ts");
  const detail = await import("../../src/app/api/conversations/[id]/route.ts");
  const tree = await import("../../src/app/api/conversations/[id]/tree/route.ts");
  const { writeCallArtifact, deleteCallArtifact } =
    await import("../../src/lib/usage/callLogArtifacts.ts");
  const { extractCanonicalTurns, hashTurnContent } =
    await import("../../open-sse/services/conversationTracker.ts");
  const headers = { cookie };
  let checks = 0;
  async function compare(id = "", query = "", isTree = false, code = 200) {
    const path = root + (id ? "/" + encodeURIComponent(id) : "") + (isTree ? "/tree" : "") + query;
    const request = new Request(base + "/api/" + path, { headers });
    const route = isTree ? tree : id ? detail : list;
    const ts = await route.GET(request, { params: Promise.resolve({ id }) });
    const rs = await api(path, { headers });
    const actual = await rs.json(),
      expected = await ts.json();
    assert.equal(ts.status, code, JSON.stringify(expected).slice(0, 110));
    assert.equal(rs.status, code, JSON.stringify(actual).slice(0, 110));
    comparedResponses(ts, rs);
    assert.deepEqual(actual, expected, path);
    checks++;
    return actual;
  }
  for (const path of ["", "/unknown", "/unknown/tree"])
    assert.equal((await api(root + path)).status, 401);
  await compare();
  const timestamp = "2025-01-02T00:00:00.000Z";
  const raw = {
    previous_response_id: "resp_parent",
    input: [
      { role: "user", content: "first" },
      { type: "function_call", arguments: "{}", name: "demo" },
      { type: "function_call_output", output: "result" },
      ...Array.from({ length: 23 }, (_, i) => ({
        content: "turn " + i,
        role: i % 2 ? "user" : "assistant",
      })),
    ],
  };
  const turns = extractCanonicalTurns(raw);
  const call = "conversation-page-log";
  const response = { status: "completed", output: [{ type: "function_call", name: "demo" }] };
  const { relPath } = writeCallArtifact({
    schemaVersion: 1,
    summary: { id: call, timestamp },
    requestBody: raw,
    pipeline: { clientRawRequest: { body: raw }, clientResponse: response },
  });
  const { relPath: foreignPath } = writeCallArtifact({
    schemaVersion: 1,
    summary: { id: call + "-foreign", timestamp },
    pipeline: { clientRawRequest: { body: raw }, clientResponse: response },
  });
  for (const [i, db] of dbs.entries()) {
    const add = db.prepare(
      "INSERT INTO agentic_conversations(id,api_key_id,fingerprint_hash,last_message_count,last_messages_hash,turn_count,first_seen_at,last_seen_at) VALUES(?, 'fixture','fp',0,'',?,?,?)"
    );
    const node = db.prepare(
      "INSERT INTO conversation_turn_nodes(rowid,id,conversation_id,parent_id,role,content_hash,last_correlation_id,first_seen_at,last_seen_at) VALUES(?,?,?,?,?,?,?,?,?)"
    );
    for (const [id, n, day] of [
      ["page", 26, 2],
      ["second", 2, 1],
      ["single", 1, 3],
      ["empty", 0, 4],
    ]) {
      add.run(id, n === 1 ? 3 : 1, timestamp, "2025-01-0" + day + "T00:00:00.000Z");
      for (let j = 0; j < n; j++) {
        const t = turns[j];
        node.run(
          day * 1000 + j,
          id + j,
          id,
          j ? id + (j - 1) : null,
          t.role,
          hashTurnContent(t),
          id === "page" ? call : null,
          timestamp,
          timestamp
        );
      }
    }
    db.prepare("INSERT INTO call_logs(id,timestamp,session_tag,status) VALUES(?,?,?,429)").run(
      call + "-retry",
      timestamp,
      "page"
    );
    db.prepare(
      "INSERT INTO call_logs(id,timestamp,session_tag,correlation_id,artifact_relpath,status,model,provider) VALUES(?,?,?,?,?,200,'demo','local')"
    ).run(call, timestamp, "page", call, i ? relPath : null);
    db.prepare("UPDATE call_logs SET api_key_id='fixture' WHERE id=?").run(call);
    db.prepare("INSERT INTO call_logs(id,timestamp,api_key_id) VALUES(?,?,'fixture')").run(
      call + "-parent",
      timestamp
    );
    db.prepare(
      "INSERT INTO call_logs(id,timestamp,api_key_id,session_tag,artifact_relpath) VALUES(?,?,'other','single',?)"
    ).run(call + "-foreign", timestamp, i ? foreignPath : null);
    if (i) {
      db.prepare("UPDATE call_logs SET response_id='resp_parent' WHERE id=?").run(call + "-parent");
    } else {
      const insert = db.prepare(
        "INSERT INTO request_detail_logs(id,timestamp,call_log_id,client_request,client_response) VALUES(?,?,?,?,?)"
      );
      insert.run(
        call + "-parent",
        timestamp,
        call + "-parent",
        null,
        JSON.stringify({ id: "resp_parent" })
      );
      insert.run(
        call + "-foreign",
        timestamp,
        call + "-foreign",
        JSON.stringify(raw),
        JSON.stringify(response)
      );
      insert.run(call, timestamp, call, JSON.stringify(raw), JSON.stringify(response));
    }
  }
  try {
    assert.equal((await compare()).total, 2);
    for (const q of [
      "?limit=0",
      "?limit=1&offset=1",
      "?offset=100",
      "?limit=nan&offset=-1",
      "?limit=1&limit=2",
      "?limit=900",
      "?limit=&offset=",
    ])
      await compare("", q);
    const { conversation } = await compare("page");
    assert.equal(conversation.isStalled, true);
    assert.equal(conversation.isGenuineContinuation, true);
    assert.equal((await compare("single")).conversation.isGenuineContinuation, false);
    for (const id of ["empty", "second"]) await compare(id);
    await compare("absent", "", false, 404);
    await compare("absent", "", true);
    await compare("second", "", true);
    for (const q of [
      "",
      "?limit=0",
      "?limit=1",
      "?limit=25",
      "?limit=501",
      "?beforeSeq=2013&limit=4",
      "?afterSeq=2010&limit=1",
      "?beforeSeq=2010&afterSeq=2020",
      "?beforeSeq=2000",
      "?afterSeq=0",
      "?beforeSeq=&limit=-1",
      "?afterSeq=NaN",
      "?afterSeq=5000",
    ])
      await compare("page", q, true);
    const history = await compare("page", "?limit=26", true);
    assert.equal(history.nodes[1].toolName, "demo");
    assert.equal(history.nodes[2].blockKind, "tool_result");
    for (const db of dbs)
      db.prepare("DELETE FROM call_logs WHERE id IN (?,?)").run(call, call + "-retry");
    assert((await compare("page", "?limit=26", true)).nodes.every((n) => !n.textPreview));
    await compare("page");
    console.log(
      checks + " paired conversation summaries, pagination, tool turns and purged content passed"
    );
  } finally {
    deleteCallArtifact(relPath);
    deleteCallArtifact(foreignPath);
    for (const db of dbs) {
      db.exec(
        "DELETE FROM conversation_turn_nodes WHERE conversation_id IN ('page','second','single','empty'); DELETE FROM agentic_conversations WHERE id IN ('page','second','single','empty');"
      );
      db.prepare("DELETE FROM call_logs WHERE id IN (?,?,?,?)").run(
        call,
        call + "-retry",
        call + "-parent",
        call + "-foreign"
      );
    }
    dbs[0]
      .prepare("DELETE FROM request_detail_logs WHERE id IN (?,?,?)")
      .run(call, call + "-parent", call + "-foreign");
  }
}
