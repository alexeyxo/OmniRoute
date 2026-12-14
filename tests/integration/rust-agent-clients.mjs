// Exercise installed clients in empty homes with synthetic keys and loopback-only models.
import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { promisify } from "node:util";

const exec = promisify(execFile);
const home = await mkdtemp(join(tmpdir(), "omni-agent-clients-"));
const token = () => randomBytes(18).toString("hex");
const password = token(),
  upstreamKey = token();
const calls = [];
let answer, previous, toolId, requested, fixturePath, fixtureValue;
const mock = createServer(async (req, res) => {
  let raw = "";
  for await (const chunk of req) raw += chunk;
  const path = new URL(req.url, "http://localhost").pathname;
  const body = JSON.parse(raw || "{}");
  const auth =
    req.headers.authorization === "Bearer " + upstreamKey ||
    req.headers["x-api-key"] === upstreamKey;
  const requestTool = !previous && !requested && body.stream && raw.includes("OMNI_LOCAL_TEST");
  const commandResult = body.input?.find?.(
    (v) => v.type === "function_call_output" && v.call_id === toolId
  );
  const fileResult = body.messages
    ?.flatMap?.((m) => m.content)
    .find((v) => v.type === "tool_result" && v.tool_use_id === toolId);
  calls.push({
    result:
      path === "/v1/responses"
        ? Boolean(commandResult && JSON.stringify(commandResult.output).includes(fixtureValue))
        : Boolean(
            fileResult &&
            !fileResult.is_error &&
            JSON.stringify(fileResult.content).includes(fixtureValue)
          ),
    path,
    auth,
    stream: body.stream === true,
    prompt: raw.includes(previous ? "OMNI_LOCAL_NEXT" : "OMNI_LOCAL_TEST"),
    context: !previous || raw.includes(previous) || body.previous_response_id === "resp_local",
    tools: body.tools?.length > 0,
  });
  if (!auth) {
    res.writeHead(401);
    res.end();
    return;
  }
  const event = (type, fields) =>
    res.write("event: " + type + "\ndata: " + JSON.stringify({ type, ...fields }) + "\n\n");
  const json = (data) => {
    res.writeHead(200, { "content-type": "application/json" });
    res.end(JSON.stringify(data));
  };
  if (body.stream)
    res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
  const usage = { input_tokens: 15, output_tokens: 4 };
  if (path === "/v1/messages") {
    const msg = {
      id: "msg_test",
      type: "message",
      role: "assistant",
      model: body.model,
      content: [],
      stop_reason: null,
      stop_sequence: null,
      usage,
    };
    if (!body.stream)
      return json({ ...msg, content: [{ type: "text", text: answer }], stop_reason: "end_turn" });
    event("message_start", { message: msg });
    if (requestTool && body.tools?.some((t) => t.name === "Read")) {
      requested = true;
      event("content_block_start", {
        index: 0,
        content_block: { type: "tool_use", id: toolId, name: "Read", input: {} },
      });
      const input = JSON.stringify({ file_path: fixturePath });
      for (const partial_json of [input.slice(0, 9), input.slice(9)])
        event("content_block_delta", {
          index: 0,
          delta: { type: "input_json_delta", partial_json },
        });
      event("content_block_stop", { index: 0 });
      event("message_delta", { delta: { stop_reason: "tool_use", stop_sequence: null }, usage });
      event("message_stop", {});
      res.end();
      return;
    }
    event("content_block_start", { index: 0, content_block: { type: "text", text: "" } });
    event("content_block_delta", { index: 0, delta: { type: "text_delta", text: answer } });
    event("content_block_stop", { index: 0 });
    event("message_delta", { delta: { stop_reason: "end_turn", stop_sequence: null }, usage });
    event("message_stop", {});
  } else if (path === "/v1/responses") {
    const block = { type: "output_text", text: answer, annotations: [] };
    const item = {
      type: "message",
      id: "msg_local",
      role: "assistant",
      status: "completed",
      content: [block],
    };
    const response = {
      id: "resp_local",
      object: "response",
      created_at: Math.floor(Date.now() / 1000),
      model: body.model,
      status: "completed",
      output: [item],
      usage: { ...usage, total_tokens: 19 },
    };
    if (!body.stream) return json(response);
    if (requestTool && body.tools?.some((t) => t.name === "exec_command")) {
      requested = true;
      const args = JSON.stringify({
        cmd: "/bin/cat fixture.txt",
        login: false,
      });
      const tool = {
        id: "fc_local",
        type: "function_call",
        call_id: toolId,
        name: "exec_command",
        arguments: "",
        status: "in_progress",
      };
      const complete = { ...tool, arguments: args, status: "completed" };
      const frame = { output_index: 0, item_id: tool.id };
      const first = { ...response, id: "resp_tool", status: "in_progress", output: [] };
      event("response.created", { sequence_number: 0, response: first });
      event("response.output_item.added", { sequence_number: 1, output_index: 0, item: tool });
      event("response.function_call_arguments.delta", {
        sequence_number: 2,
        ...frame,
        delta: args.slice(0, 9),
      });
      event("response.function_call_arguments.delta", {
        sequence_number: 3,
        ...frame,
        delta: args.slice(9),
      });
      event("response.function_call_arguments.done", {
        sequence_number: 4,
        ...frame,
        arguments: args,
      });
      event("response.output_item.done", { sequence_number: 5, output_index: 0, item: complete });
      event("response.completed", {
        sequence_number: 6,
        response: { ...first, status: "completed", output: [complete] },
      });
      res.end();
      return;
    }
    event("response.created", {
      sequence_number: 0,
      response: { ...response, status: "in_progress", output: [] },
    });
    event("response.output_item.added", {
      sequence_number: 1,
      output_index: 0,
      item: { ...item, status: "in_progress", content: [] },
    });
    event("response.content_part.added", {
      sequence_number: 2,
      item_id: item.id,
      output_index: 0,
      content_index: 0,
      part: { ...block, text: "" },
    });
    event("response.output_text.delta", {
      sequence_number: 3,
      item_id: item.id,
      output_index: 0,
      content_index: 0,
      delta: answer,
    });
    event("response.output_text.done", {
      sequence_number: 4,
      item_id: item.id,
      output_index: 0,
      content_index: 0,
      text: answer,
    });
    event("response.content_part.done", {
      sequence_number: 5,
      item_id: item.id,
      output_index: 0,
      content_index: 0,
      part: block,
    });
    event("response.output_item.done", { sequence_number: 6, output_index: 0, item });
    event("response.completed", { sequence_number: 7, response });
  } else if (path === "/v1/messages/count_tokens") return json({ input_tokens: 15 });
  else {
    if (!body.stream) res.writeHead(404);
    res.end();
    return;
  }
  res.end();
});
mock.listen(0, "127.0.0.1");
await once(mock, "listening");
const env = {
  PATH: process.env.PATH,
  HOME: home,
  TMPDIR: home,
  OMNIROUTE_UI: resolve("target/dashboard"),
  API_PORT: "0",
  REQUIRE_API_KEY: "true",
  DATA_DIR: join(home, "data"),
  INITIAL_PASSWORD: password,
  ARENA_ELO_SYNC_ENABLED: "false",
  OPENROUTER_PROVIDER_STATS_ENABLED: "false",
};
const server = spawn(resolve(process.env.RUST_BINARY || "target/release/omniroute"), ["--server"], {
  env,
  cwd: home,
  stdio: ["ignore", "pipe", "inherit"],
});
const done = once(server, "exit");
try {
  const [msg] = await Promise.race([
    once(server.stdout, "data"),
    done.then(() => {
      throw Error("Server exited");
    }),
  ]);
  const origin = new URL(String(msg).split(" ")[1]).origin;
  let cookie = "";
  const post = async (path, body) => {
    const res = await fetch(origin + "/api/" + path, {
      method: "POST",
      headers: { cookie, "content-type": "application/json" },
      body: JSON.stringify(body),
    });
    assert.ok(res.ok, path + " " + res.status);
    if (!cookie) cookie = res.headers.get("set-cookie").split(";")[0];
    return res.json();
  };
  await post("auth/login", { password });
  const { key } = await post("keys", { name: "isolated client" });
  for (const resource of ["messages", "responses"]) {
    const denied = await fetch(origin + "/v1/" + resource, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    });
    assert.equal(denied.status, 401, resource + " must require a key");
    await denied.arrayBuffer();
  }
  assert.equal(calls.length, 0);

  for (const name of ["codex", "claude"]) {
    const isCodex = name === "codex";
    const prefix = isCodex ? "fixture-responses" : "fixture-messages";
    const { node } = await post("provider-nodes", {
      name: prefix,
      prefix,
      type: isCodex ? "openai-compatible" : "anthropic-compatible",
      apiType: isCodex ? "responses" : "chat",
      baseUrl: "http://127.0.0.1:" + mock.address().port + "/v1",
    });
    await post("providers", { name: "Local " + name, provider: node.id, apiKey: upstreamKey });
    const dir = join(home, name),
      cwd = join(dir, "empty");
    await mkdir(cwd, { recursive: true });
    requested = false;
    toolId = "call_" + token();
    fixturePath = join(cwd, "fixture.txt");
    fixtureValue = token();
    await writeFile(fixturePath, fixtureValue + "\n");
    const prompt = "OMNI_LOCAL_TEST. Read fixture.txt. Reply with the test marker.";
    const client = {
      PATH: env.PATH,
      HOME: dir,
      TMPDIR: dir,
      NO_PROXY: "localhost,127.0.0.1",
      HTTP_PROXY: "http://127.0.0.1:1",
      HTTPS_PROXY: "http://127.0.0.1:1",
      CI: "true",
      TERM: "dumb",
      NO_COLOR: "1",
    };
    if (isCodex) {
      client.CODEX_HOME = dir;
      client.OMNI_FIXTURE_KEY = key;
      await writeFile(
        join(dir, "config.toml"),
        `sandbox_mode = "read-only"
model_provider = "fixture"
model = "${prefix}/gpt-5.4"
check_for_update_on_startup = false
[model_providers.fixture]
name = "Loopback"
base_url = "${origin}/v1"
env_key = "OMNI_FIXTURE_KEY"
wire_api = "responses"
request_max_retries = 0
stream_max_retries = 0
`
      );
    } else {
      Object.assign(client, {
        ANTHROPIC_BASE_URL: origin,
        ANTHROPIC_API_KEY: key,
        CLAUDE_CONFIG_DIR: dir,
        CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
        DISABLE_AUTOUPDATER: "1",
        DISABLE_TELEMETRY: "1",
        ANTHROPIC_SMALL_FAST_MODEL: prefix + "/claude-sonnet-4",
      });
    }
    const args = isCodex
      ? ["exec", "--skip-git-repo-check", "--sandbox", "read-only", "--json", prompt]
      : [
          "-p",
          prompt,
          "--model",
          prefix + "/claude-sonnet-4",
          "--output-format",
          "json",
          "--strict-mcp-config",
          "--permission-mode",
          "plan",
        ];
    const opts = { cwd, env: client, timeout: 35000, maxBuffer: 1024 * 1024 };
    calls.length = 0;
    const version = (await exec(name, ["--version"], opts)).stdout.trim();
    try {
      previous = null;
      for (const resume of [false, true]) {
        calls.length = 0;
        answer = "OMNI_OK_" + token().slice(0, 8);
        const followup = "OMNI_LOCAL_NEXT. Reply with the new test marker.";
        const nextArgs = isCodex
          ? ["exec", "resume", "--last", "--skip-git-repo-check", "--json", followup]
          : ["--continue", "-p", followup, ...args.slice(2)];
        const run = exec(name, resume ? nextArgs : args, opts);
        run.child.stdin.end();
        const { stdout } = await run;
        const output = isCodex
          ? stdout
              .trim()
              .split("\n")
              .map((s) => JSON.parse(s))
              .findLast((e) => e.type === "item.completed" && e.item.type === "agent_message")?.item
              .text
          : JSON.parse(stdout).result;
        assert.equal(output, answer);
        if (!resume) {
          assert(requested, "Expected tool missing from request");
          assert(
            calls.some((c) => c.result && c.stream),
            "Tool result was not returned through the router"
          );
        }
        assert(calls.every((c) => c.auth));
        assert(
          calls.some(
            (c) =>
              c.prompt &&
              c.context &&
              c.tools &&
              c.stream &&
              c.path === (isCodex ? "/v1/responses" : "/v1/messages")
          )
        );
        console.log(
          version,
          resume ? "resume with context" : "tool round trip",
          "passed",
          calls.length
        );
        previous = answer;
      }
    } catch (error) {
      console.error(name, calls, "exit", error.code);
      if (process.env.DEBUG_CLIENT)
        console.error(
          [error.stdout, error.stderr]
            .join(" ")
            .replaceAll(key, "<redacted>")
            .replaceAll(upstreamKey, "<redacted>")
            .slice(-750)
        );
      process.exitCode = 1;
    }
  }
} finally {
  if (server.exitCode === null) server.kill();
  await done;
  mock.closeAllConnections();
  mock.close();
  await rm(home, { force: true, recursive: true });
}
