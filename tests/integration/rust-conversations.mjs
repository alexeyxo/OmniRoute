import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import {
  resolveConversationId,
  resolveClientSessionId,
  extractCanonicalTurns,
  hashTurnContent,
} from "../../open-sse/services/conversationTracker.ts";
import { getMultiTurnConversationById } from "../../src/lib/db/agenticConversations.ts";

export async function conversationChat({ base, cookie, send, hold }) {
  const first = await send("/api/keys", { name: "Conversation A" });
  const second = await send("/api/keys", { name: "Conversation B" });
  const get = async (path) => {
    const response = await fetch(base + "/api/conversations" + path, { headers: { cookie } });
    assert.equal(response.status, 200);
    return response.json();
  };
  const details = (enabled) =>
    send("/api/settings/database", { logs: { callLogPipelineEnabled: enabled } }, "PATCH");
  const user = (content) => ({ role: "user", content });
  const reply = (content) => ({ role: "assistant", content });
  const original = [user("conversation fixture"), reply("first answer"), user("next")];
  const pairs = new Map();
  const reverse = new Map();
  let n = 0;
  async function ask(
    messages,
    {
      key = first,
      headers = {},
      model = "localrtk/demo",
      extra = {},
      pause = false,
      privateChat = false,
    } = {}
  ) {
    const body = { model, messages, ...extra };
    const response = await fetch(base + "/v1/chat/completions", {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: "Bearer " + key.key,
        ...headers,
      },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(20000),
    });
    assert.equal(response.status, 200);
    const id = response.headers.get("x-conversationid");
    if (privateChat) {
      assert.equal(id, null);
      await response.text();
      return;
    }
    assert(id);
    let liveId = null;
    if (pause) {
      try {
        const { conversation } = await get("/" + id);
        assert.equal(conversation.isActive, true);
        liveId = conversation.activeCallLogId;
        assert(liveId);
      } finally {
        hold.release();
      }
    }
    await response.text();
    const { conversationId: ref } = await resolveConversationId({
      body,
      model,
      apiKeyId: key.id,
      clientSessionIdHeader: headers["x-omniroute-session-id"],
      clientSessionId: resolveClientSessionId(new Headers(headers), body),
      correlationId: "ts-check-" + ++n,
    });
    if (pairs.has(ref)) assert.equal(id, pairs.get(ref), "same conversation " + n);
    if (reverse.has(id)) assert.equal(ref, reverse.get(id), "separate conversations " + n);
    pairs.set(ref, id);
    reverse.set(id, ref);
    const { conversation } = await get("/" + id);
    const expected = getMultiTurnConversationById(ref);
    assert.equal(conversation.apiKeyId, key.id);
    assert.equal(conversation.fingerprintHash, expected.fingerprintHash);
    assert.equal(conversation.turnCount, expected.turnCount);
    assert.equal(conversation.isActive, false);
    assert.equal(conversation.activeCallLogId, null);
    assert.equal(conversation.lastStatus, 200);
    if (liveId) assert.equal(conversation.lastCallLogId, liveId);
    return id;
  }
  await details(true);
  const id = await ask(original);
  const transcript = await get("/" + id + "/tree");
  assert.equal(transcript.nodes.length, 3);
  let parent = id;
  const turns = extractCanonicalTurns({ messages: original });
  for (const [i, node] of transcript.nodes.entries()) {
    assert.equal(node.textPreview, turns[i].text);
    assert.equal(node.parentId, i ? parent : null);
    parent = createHmac("sha256", "omniroute-conversation-fingerprint-v1")
      .update(parent + " " + hashTurnContent(turns[i]))
      .digest("hex");
    assert.equal(node.id, parent);
  }
  // A relay session groups usage receipts but must not suppress tracking.
  assert.equal(await ask(original, { headers: { "x-session-id": "relay-fixture" } }), id);
  const more = [...original, reply("step"), user("resume")];
  await ask(more);
  await ask(more);
  await ask([...more.slice(2), reply("next answer"), user("truncated")]);
  assert.equal((await get("/" + id + "/tree")).nodes.length, 7);
  assert.notEqual(await ask([...original.slice(0, 2), user("edited")]), id);
  assert.notEqual(await ask(original, { key: second }), id);
  // Match the eight-turn load profile and verify persisted state in both runtimes.
  const growing = [user("sequence 0")];
  const sequenceId = await ask(growing);
  for (let turn = 1; turn < 8; turn++) {
    growing.push(reply("answer " + (turn - 1)), user("sequence " + turn));
    assert.equal(await ask(growing), sequenceId);
  }
  assert.equal((await get("/" + sequenceId + "/tree")).nodes.length, 15);
  assert.notEqual(await ask(growing, { key: second }), sequenceId);
  const constant = { headers: { "x-opencode-session": "local-test" } };
  const batch = [user("same client"), reply("a")];
  await ask(batch, constant);
  await ask([...batch, user("new model")], {
    ...constant,
    model: "localrtk/other",
    extra: { tools: [{ type: "function", function: { name: "test" } }] },
  });
  const external = await ask(original, {
    headers: { "x-omniroute-session-id": "explicit-fixture" },
  });
  assert.equal(external, "explicit-fixture");
  assert.deepEqual(await get("/" + external + "/tree"), { nodes: [], hasMore: false });
  await ask([user("stream fixture"), reply("keep"), user("hold SSE")], {
    extra: { stream: true },
    pause: true,
  });
  const before = await get("");
  await ask([user("private"), reply("hidden")], {
    headers: { "x-omniroute-no-log": "yes" },
    privateChat: true,
  });
  const privateKey = await send("/api/keys", { name: "Conversation privacy", noLog: true });
  await ask([user("private key"), reply("hidden")], { key: privateKey, privateChat: true });
  assert.deepEqual(await get(""), before);

  // A replay arriving before its peers finish must not duplicate the chain.
  const parallel = await Promise.all(
    Array.from({ length: 8 }, async () => {
      const res = await fetch(base + "/v1/chat/completions", {
        method: "POST",
        headers: { "content-type": "application/json", authorization: "Bearer " + second.key },
        body: JSON.stringify({
          model: "localrtk/demo",
          messages: [user("concurrent fixture"), reply("concurrent answer")],
        }),
        signal: AbortSignal.timeout(20000),
      });
      await res.text();
      assert.equal(res.status, 200);
      return res.headers.get("x-conversationid");
    })
  );
  assert(parallel[0] && parallel.every((x) => x === parallel[0]));
  const repeated = (await get("/" + parallel[0])).conversation;
  assert.equal(repeated.turnCount, 8);
  assert.equal(repeated.isActive, false);
  assert.equal((await get("/" + parallel[0] + "/tree")).nodes.length, 2);
  console.log("Eight concurrent replays preserved one conversation and one copy of each turn");
  await details(false);
  const hidden = await ask([user("detail logging disabled"), reply("hidden")]);
  assert((await get("/" + hidden + "/tree")).nodes.every((n) => n.textPreview === ""));
  console.log(
    n + " paired conversation tracking decisions, stream lifetime, privacy and HMAC chain passed"
  );
  return async function checkRestart(origin) {
    base = origin;
    assert.equal((await get("/" + sequenceId + "/tree")).nodes.length, 15);
    assert.equal((await get("/" + sequenceId)).conversation.turnCount, 8);
    assert.equal((await get("/" + id + "/tree")).nodes.length, 7);
    assert.equal((await get("/" + id)).conversation.isActive, false);
  };
}
