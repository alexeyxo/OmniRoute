// The HTTP MCP handshake may be an SSE frame or an ordinary JSON document.
export async function protocols({ group, api, post, get, test, checks, base, cookie }) {
  const patch = (update) => api("PATCH", "settings", update);
  const call = async (path, method, headers = {}, body) => {
    const response = await fetch(base + path, {
      method,
      headers: {
        cookie,
        "content-type": "application/json",
        accept: "application/json, text/event-stream",
        ...headers,
      },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(4500),
    });
    checks.push({ action: method + " " + path, status: response.status, fields: [] });
    test(response.ok, method + " " + path + " " + response.status);
    return response;
  };
  await group("MCP", async () => {
    const icon =
      "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAFgwJ/lbMcXwAAAABJRU5ErkJggg==";
    await patch({
      mcpEnabled: true,
      mcpTransport: "streamable-http",
      customFaviconBase64: "data:image/png;base64," + icon,
    });
    const image = await call("/api/settings/favicon", "GET");
    test(
      image.headers.get("content-type") === "image/png" &&
        Buffer.from(await image.arrayBuffer()).toString("base64") === icon,
      "favicon content"
    );
    checks.at(-1).fields = ["image/png", "bytes"];
    const url = "/api/mcp/stream";
    const rpc = {
      id: 7,
      jsonrpc: "2.0",
      method: "initialize",
      params: {
        clientInfo: { name: "fixture", version: "1" },
        capabilities: {},
        protocolVersion: "2025-03-26",
      },
    };
    const init = await call(url, "POST", {}, rpc);
    const session = init.headers.get("mcp-session-id");
    const raw = await init.text();
    const data = JSON.parse(
      raw
        .split("\n")
        .find((l) => l.startsWith("data:"))
        ?.slice(5) ?? raw
    );
    test(session && data.id === 7 && data.result?.capabilities?.tools, "mcp initialize");
    checks.at(-1).fields = ["mcp-session-id", "id", "result.capabilities.tools"];
    if (!session) return;
    const h = { "mcp-session-id": session };
    const pending = fetch(base + url, {
      headers: { cookie, ...h, accept: "text/event-stream" },
      signal: AbortSignal.timeout(5500),
    });
    await new Promise((resolve) => setTimeout(resolve, 300));
    const close = fetch(base + url, {
      method: "DELETE",
      headers: { cookie, ...h },
      signal: AbortSignal.timeout(5500),
    });
    const [live, closed] = await Promise.all([pending, close]);
    checks.push({ action: "GET " + url, status: live.status, fields: [] });
    test(live.status === 200, "mcp session stream " + live.status);
    test(live.headers.get("content-type")?.includes("text/event-stream"), "mcp SSE");
    checks.at(-1).fields = ["text/event-stream"];
    await live.body?.cancel();
    checks.push({ action: "DELETE " + url, status: closed.status, fields: [] });
    test(closed.ok, "mcp session delete " + closed.status);
    await closed.body?.cancel();
    const expired = await fetch(base + url, {
      method: "GET",
      headers: { cookie, ...h, accept: "text/event-stream" },
      signal: AbortSignal.timeout(3500),
    });
    await expired.body?.cancel();
    test(expired.status === 404, "closed MCP session accepted or wrong response " + expired.status);
    checks.at(-1).fields = ["subsequent GET returns 404"];
    await patch({ mcpEnabled: false, mcpTransport: "stdio" });
  });
  await group("agents", async () => {
    const result = await post(
      "/a2a",
      {
        jsonrpc: "2.0",
        id: 9,
        method: "message/send",
        params: { skill: "quota-management", message: { content: "summary" } },
      },
      { "result.task.state": "completed" }
    );
    const id = result.result.task.id;
    const path = "a2a/tasks/" + id,
      t = "/api/a2a/tasks/[id]";
    await get(path, { "task.state": "completed", "task.id": id }, t);
    await api("POST", path + "/cancel", {}, {}, 400, t + "/cancel");
    const cancellation = checks.at(-1);
    await get(path, { "task.state": "completed" }, t);
    cancellation.fields = ["state remains completed"];
  });
}
