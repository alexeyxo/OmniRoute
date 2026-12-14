import { paired } from "./rust-evidence.mjs";
import assert from "node:assert/strict";
import { join } from "node:path";
import { writeFile, readFile, mkdir, rm } from "node:fs/promises";

export default async function wave(ctx) {
  const { home, bin, db, ref, cookie, origin, call, pair, nativeFetch } = ctx;
  const errors = [];
  const check = async (...args) => {
    try {
      return await pair(...args);
    } catch (e) {
      errors.push(e.message.slice(0, 490));
      return {};
    }
  };
  const read = async (path, method = "GET", status = 200, body) => {
    const response = await call(path, method, body);
    const raw = await response.text();
    assert.equal(response.status, status, path + " " + raw.slice(0, 150));
    return raw ? JSON.parse(raw) : null;
  };
  for (const route of [
    "chaos/config",
    "settings/local-corpus",
    "settings/notion",
    "settings/obsidian",
    "settings/pii",
    "settings/quota-store",
    "providers/web-session-contract",
    "providers/free-onboarding",
    "guardrails",
    "plugins/marketplace",
    "middleware/hooks",
    "services/9router/models",
    "settings/free-proxies",
    "settings/free-proxies/stats",
    "v1/management/proxy-subscriptions",
  ]) {
    await check(route, "GET", 200);
  }
  await check("chaos/config", "PUT", 200, {
    enabled: true,
    providerOverrides: [{ providerId: "bench" }],
  });
  await check("chaos/config", "GET", 200);
  await check("chaos/config", "DELETE", 200);
  await check("settings/quota-store", "PUT", 200, { driver: "sqlite" });
  await check("settings/cli-versions", "PUT", 200, { claude: "2.3.1", codex: "2.1.0" });
  await check("settings/cli-versions", "GET", 200);
  await check("settings/pii", "PUT", 200, { enabledTypes: ["email", "ssn"] });
  await check("settings/pii/test", "POST", 200, { pattern: "a+", sampleText: "aa b a" });
  await check("settings/local-corpus", "POST", 200, { rootPath: bin });
  await check("settings/local-corpus", "GET", 200);
  for (const name of ["notion", "obsidian", "local-corpus"])
    await check("settings/" + name, "DELETE", 200);
  await check("providers/free-onboarding", "POST", 400, {
    confirmed: true,
    providerIds: ["invalid-fixture"],
  });
  await check("middleware/hooks", "POST", 201, { name: "demo", code: "return request;" });
  await check("middleware/hooks/[name]", "GET", 200, undefined, { name: "demo" });
  await check(
    "middleware/hooks/[name]",
    "PUT",
    200,
    { description: "demo hook", priority: 123 },
    { name: "demo" }
  );
  await check("middleware/hooks/[name]", "DELETE", 200, undefined, { name: "demo" });
  for (const conn of [db, ref])
    conn
      .prepare(
        "INSERT INTO proxy_registry(id,name,type,host,port) VALUES('p','proxy','http','127.0.0.1',31555)"
      )
      .run();
  const pool = "settings/proxies/pool";
  await check(pool, "GET", 400);
  await check(pool, "PUT", 200, { scope: "global", proxyId: "p" });
  const assigned = await read(pool + "?scope=global");
  assert.equal(assigned.members[0].proxyId, "p");
  await check(pool, "PATCH", 200, { scope: "global", strategy: "random" });
  assert.equal(
    (await read("admin/proxy-pool-visibility?scope=global")).members[0].display,
    "http://127.0.0.1:31555"
  );
  await check(pool, "DELETE", 200, { scope: "global", proxyId: "p" });
  await check("settings/proxies/batch-activate", "POST", 200, {
    ids: ["p", "unknown"],
    status: "inactive",
  });
  await check("settings/proxies/batch-delete", "POST", 200, { ids: ["p", "unknown"] });
  const bulk = { items: [{ name: "fixture", type: "http", host: "localhost", port: 3128 }] };
  assert.equal((await read("settings/proxies/bulk-import", "POST", 200, bulk)).created, 1);
  assert.equal((await read("settings/proxies/bulk-import", "POST", 200, bulk)).updated, 1);
  const sub = "v1/management/proxy-subscriptions";
  const created = await read(sub, "POST", 201, {
    name: "fixture",
    url: "https://user:secret@example.invalid/list",
  });
  assert.equal(created.url, "https://example.invalid/list");
  const url = sub + "/" + created.id;
  assert.deepEqual(await read(url), created);
  assert.deepEqual((await read(url + "/nodes")).nodes, []);
  assert.equal((await read(url, "PATCH", 200, { name: "renamed" })).name, "renamed");
  await read(url, "DELETE");
  await check(sub + "/[id]", "GET", 404, undefined, { id: created.id });
  for (const name of [
    "cache/reasoning",
    "a2a/tasks/history",
    "sync/tokens",
    "models/probe",
    "analytics/auto-routing",
  ])
    await check(name, "GET", 200);
  for (const name of ["cache/reasoning", "models/probe"]) await check(name, "DELETE", 200, {});
  for (const name of ["logs/[id]", "webhooks/[id]/deliveries"])
    await check(name, "GET", 404, undefined, { id: "missing" });
  const issued = await read("sync/tokens", "POST", 201, { name: "fixture", ttl: "2h" });
  assert.match(issued.token, /^osync_/);
  assert.equal((await read("sync/tokens")).tokens[0].token, undefined);
  assert.ok((await read("sync/tokens/" + issued.syncToken.id, "DELETE")).syncToken.revokedAt);
  db.prepare(
    "insert into reasoning_cache values ('test','demo','m','x',1,datetime('now'),unixepoch()+180)"
  ).run();
  assert.equal((await read("cache/reasoning?provider=demo")).stats.totalChars, 1);
  assert.equal((await read("cache/reasoning?toolCallId=test", "DELETE")).cleared, 1);
  await check("cli-tools/guide-settings/[toolId]", "GET", 400, undefined, { toolId: "opencode" });
  await read("cli-tools/letta-settings", "POST", 400, []);
  await read("cli-tools/whycodes-settings", "POST", 400, { baseUrl: "http://localhost:20128" });
  const cliCfg = { baseUrl: "http://127.0.0.1:20128", model: "demo/model", apiKey: "demo-key" };
  for (const tool of ["qwen", "letta", "pi", "grok-build", "whycodes"]) {
    const path = "cli-tools/" + tool + "-settings";
    await check(path, "GET", 200);
    if (tool === "pi") {
      const folder = join(home, "native-config/.pi/agent");
      await mkdir(folder, { recursive: true });
      await writeFile(
        join(folder, "models.json"),
        JSON.stringify({ providers: { unrelated: { name: "retained" } } })
      );
    }
    if (tool === "whycodes") await read(path, "POST", 200, cliCfg);
    else await check(path, "POST", 200, cliCfg);
    const contents = await read(path);
    assert.ok(!JSON.stringify(contents).includes("demo-key"));
    if (tool === "whycodes") {
      assert.equal(contents.hasOmniRoute, true);
      continue;
    }
    await check(path, "DELETE", 200);
    if (tool === "pi")
      assert.deepEqual(
        JSON.parse(await readFile(join(home, "native-config/.pi/agent/models.json"), "utf8"))
          .providers,
        { unrelated: { name: "retained" } }
      );
  }
  for (const name of ["plugins", "cli-tools/logs", "settings/transfer/catalog"])
    await check(name, "GET", 200);
  await check("plugins/scan", "POST", 200, {});
  await check("plugins/[name]", "GET", 404, undefined, { name: "missing" });
  await check("plugins/[name]/config", "GET", 404, undefined, { name: "missing" });
  const source = join(home, ".omniroute/plugin-sources/demo");
  await mkdir(source, { recursive: true });
  await writeFile(
    join(source, "plugin.json"),
    JSON.stringify({
      name: "demo",
      version: "1.0.0",
      configSchema: { limit: { type: "number", min: 1, max: 5 } },
    })
  );
  await writeFile(join(source, "index.js"), "throw new Error('must not execute on scan')");
  await read("plugins", "POST", 400, { path: home });
  await read("plugins", "POST", 201, { path: source });
  assert.equal((await read("plugins/demo")).plugin.enabled, false);
  await read("plugins/demo/config", "PUT", 200, { config: { limit: 3 } });
  await read("plugins/demo/config", "PUT", 400, { config: { limit: 7 } });
  assert.equal((await read("plugins/demo/config")).config.limit, 3);
  await read("plugins/demo", "DELETE");
  assert.equal((await read("omniroute/status")).gateway, "healthy");
  for (const method of ["POST", "DELETE", "GET", "ROTATE"]) {
    const r = await nativeFetch(
      origin + "/api/settings/oneproxy" + (method === "ROTATE" ? "/rotate" : ""),
      { headers: { cookie }, method: method === "ROTATE" ? "POST" : method, redirect: "manual" }
    );
    assert.equal(r.status, 308);
    assert.equal(
      r.headers.get("location"),
      "/api/settings/free-proxies" + (["POST", "ROTATE"].includes(method) ? "/sync" : "")
    );
  }
  const account = "wave-account";
  for (const conn of [db, ref])
    conn
      .prepare(
        "INSERT INTO provider_connections(id,provider,name,auth_type,is_active,created_at,updated_at) VALUES(?,'openai','wave','apikey',1,datetime('now'),datetime('now'))"
      )
      .run(account);
  await check(
    "providers/[id]/test-message",
    "PUT",
    200,
    { modelId: "openai/fixture" },
    { id: account }
  );
  await check("providers/[id]/test-message", "GET", 200, undefined, { id: account });
  const edited = await read("providers/" + account, "PATCH", 200, { name: "wave-edited" });
  assert.equal(edited.connection.name, "wave-edited");
  await check("providers", "PATCH", 200, { ids: [account, "missing"], isActive: false });
  assert.equal(
    db.prepare("SELECT is_active FROM provider_connections WHERE id=?").get(account).is_active,
    0
  );
  await check("providers", "DELETE", 200, { ids: [account] });
  assert.equal(
    db.prepare("SELECT id FROM provider_connections WHERE id=?").get(account),
    undefined
  );
  await check("db-backups", "PATCH", 200, { keepLatest: 3, retentionDays: 0 });
  await read("db-backups", "PUT", 200, {});
  await read("db-backups", "PUT", 200, {});
  const cleaned = await read("db-backups", "DELETE", 200, { keepLatest: 1 });
  assert.ok(cleaned.deletedFiles >= 1);
  assert.equal(cleaned.keptBackupFamilies, 1);
  for (const path of [
    "local/redis/status",
    "providers/cursor/agent-availability",
    "providers/devin-cli-agentic/auth-status",
  ])
    await check(path, "GET", 200);
  for (const op of ["start", "stop"]) await check("local/redis/" + op, "POST", 503, {});
  const mockCLI = async (name, js) =>
    writeFile(join(bin, name), "#!/usr/bin/env node\n" + js, { mode: 0o700 });
  await mockCLI("podman", 'console.log(process.argv.slice(2).join(" "))');
  assert.ok(
    (await pair("local/redis/start", "POST", 200, {})).stdout.includes("127.0.0.1:6379:6379")
  );
  assert.equal((await pair("local/redis/stop", "POST", 200, {})).stdout, "stop omniroute-redis");
  db.prepare(
    "INSERT OR REPLACE INTO key_value(namespace,key,value) VALUES('settings','headroomUrl',?)"
  ).run(JSON.stringify("http://127.0.0.1:" + ctx.headPort));
  for (const [binary, prefix] of [
    ["opencode", "services/opencode-server"],
    ["headroom", "headroom"],
  ]) {
    await mockCLI(
      binary,
      'require("node:http").createServer((req,res)=>{res.setHeader("content-type","application/json");res.end(JSON.stringify({healthy:true,version:"fixture"}))}).listen(Number(process.argv[process.argv.indexOf("--port")+1]),"127.0.0.1")'
    );
    const live = await read(prefix + "/start", "POST");
    try {
      assert.ok(live.pid > 0);
      let state;
      for (let n = 0; n < 30; n++) {
        state = await read(prefix + "/status");
        if (state.state === "running" || state.running) break;
        await new Promise((resolve) => setTimeout(resolve, 50));
      }
      assert.ok(state.running || state.state === "running");
      assert.equal((await read(prefix + "/start", "POST")).pid, live.pid);
    } finally {
      await read(prefix + "/stop", "POST");
    }
    await rm(join(bin, binary));
  }
  await rm(join(bin, "podman"));
  for (const name of [
    "settings/quota/state",
    "settings/authz-inventory",
    "pricing/unpriced-usage",
    "session-pools",
  ])
    await check(name, "GET", 200);
  await check("session-pools/[provider]", "GET", 200, undefined, { provider: "openai" });
  for (const c of [db, ref])
    c.prepare(
      "INSERT INTO provider_quota_state(connection_id,model,tokens_used,token_limit,window_start,window_reset) VALUES ('q','m',10,10,0,1),('q','other',98,100,0,0)"
    ).run();
  await check("settings/quota/state", "POST", 200, {
    action: "clear_connection",
    connectionId: "q",
    model: "m",
  });
  await check("settings/quota/state", "GET", 200);
  assert.equal((await read("settings/quota/state")).analytics.exhaustedConnections, 1);
  await check("settings/quota/state", "POST", 200, { action: "reset_expired" });
  const doc = await call("docs", "GET", undefined, {});
  assert.equal(doc.status, 200);
  assert.equal(
    await doc.text(),
    await (await import("../../src/app/api/docs/route.ts")).GET().text()
  );
  assert.equal((await read("cli-tools/detect?tool=claude")).name, "Claude Code");
  assert.equal((await read("cli-tools/all-statuses")).claude.detection.command, "claude");
  const health = await read("v1/models/health?ids=unknown,unknown");
  assert.equal(health.data.filter((x) => x.id === "unknown" && x.state === "unknown").length, 1);
  await read("v1/models/health", "HEAD");
  const keyId = "wave-key";
  for (const conn of [db, ref])
    conn
      .prepare(
        "INSERT INTO api_keys(id,name,key,created_at,scopes) VALUES(?,'wave','fixture-wave',datetime('now'),'[]')"
      )
      .run(keyId);
  await check("keys/[id]/usage-limits", "GET", 200, undefined, { id: keyId });
  await check(
    "keys/[id]/self-service",
    "PUT",
    200,
    { sharedQuotaProviders: ["openai", "codex", "openai"], anthropicRateLimitHeaders: "strip" },
    { id: keyId }
  );
  await check("keys/[id]/self-service", "GET", 200, undefined, { id: keyId });
  await check("usage/provider-window-costs", "GET", 400);
  db.prepare(
    "INSERT INTO usage_history(provider,model,api_key_id,timestamp,success,tokens_input,tokens_output,provider_cost_usd) VALUES('wave','fixture',?,?,1,10,20,0.5)"
  ).run(keyId, new Date().toISOString());
  const costs = await read("usage/provider-window-costs?provider=wave");
  assert.equal(costs.totalCostUsd, 0.5);
  assert.equal(costs.rows[0].totalTokens, 30);
  assert.equal((await call("v1/me/status")).status, 401);
  const myKey = await read("keys", "POST", 201, { name: "wave-self" });
  const mine = await call("v1/me/status", "GET", undefined, {
    authorization: "Bearer " + myKey.key,
  });
  assert.equal(mine.status, 200);
  assert.equal((await mine.json()).apiKey.name, "wave-self");
  const sys = await read("system/metrics?keyUsageLimits=1");
  assert.ok(
    sys.process.pid > 0 && sys.host.memory.totalBytes > 0 && sys.process.memory.rssBytes > 0
  );
  assert.equal((await nativeFetch(origin + "/metrics")).status, 401);
  for (const authorization of [
    "Bearer wave-metrics",
    "Basic " + Buffer.from("user:wave-metrics").toString("base64"),
  ]) {
    const r = await nativeFetch(origin + "/metrics", { headers: { authorization } });
    assert.equal(r.status, 200);
    assert.match(
      await r.text(),
      /omniroute_requests_total\{key_name="unknown-key",model="fixture",provider="wave"/
    );
  }
  await read("settings", "PUT", 200, { usageTokenBuffer: 7 });
  assert.equal((await read("settings")).usageTokenBuffer, 7);
  const eligible = (await read("providers/free-onboarding")).providers[0];
  const consent = { providerIds: [eligible.id], confirmed: true };
  assert.equal(
    (await read("providers/free-onboarding", "POST", 200, consent)).results[0].status,
    "created"
  );
  assert.equal(
    (await read("providers/free-onboarding", "POST", 200, consent)).results[0].status,
    "skipped"
  );
  db.prepare(
    "INSERT INTO free_proxies(id,source,host,port) VALUES('temporary','webshare','127.0.0.1',8080)"
  ).run();
  assert.equal((await read("settings/free-proxies?source=webshare", "DELETE")).deleted, 1);
  db.prepare(
    "INSERT INTO call_logs(id,timestamp,provider,model,method,path,status,response_body,api_key_id) VALUES ('wave-log',datetime('now'),'demo','fixture','POST','/v1/chat/completions',200,?,?)"
  ).run(JSON.stringify({ id: "previous" }), keyId);
  db.prepare(
    "INSERT INTO call_logs(id,timestamp,provider,model,method,path,status,request_body,api_key_id) VALUES ('wave-child',datetime('now'),'demo','fixture','POST','/v1/chat/completions',200,?,?)"
  ).run(JSON.stringify({ previous_response_id: "previous" }), keyId);
  assert.equal((await read("logs/wave-child")).parentLogId, "wave-log");
  db.prepare("UPDATE call_logs SET api_key_id='other' WHERE id='wave-log'").run();
  assert.equal((await read("logs/wave-child")).parentLogId, null);
  db.prepare("INSERT INTO webhooks(id,url) VALUES ('wave-hook','https://example.invalid/')").run();
  db.prepare(
    "INSERT INTO webhook_deliveries(webhook_id,event_type,status) VALUES('wave-hook','test','success')"
  ).run();
  assert.equal((await read("webhooks/wave-hook/deliveries")).deliveries[0].eventType, "test");
  await read("settings/notion", "POST", 400, {});
  const obsidian = (await import("node:http")).createServer((req, res) => {
    res.setHeader("content-type", "application/json");
    res.end(
      JSON.stringify({ authenticated: req.headers.authorization === "Bearer fixture-obsidian" })
    );
  });
  await new Promise((resolve) => obsidian.listen(0, "127.0.0.1", resolve));
  try {
    const baseUrl = "http://127.0.0.1:" + obsidian.address().port;
    await read("settings/obsidian", "POST", 200, { token: "fixture-obsidian", baseUrl });
    assert.equal((await read("settings/obsidian")).connected, true);
    const stored = db
      .prepare("SELECT value FROM key_value WHERE namespace='obsidian' AND key='api_key'")
      .get();
    assert.ok(stored && !stored.value.includes("fixture-obsidian"));
    await read("settings/obsidian", "DELETE");
  } finally {
    obsidian.close();
  }
  if (errors.length) throw Error(errors.join("\n"));
  await services(ctx, read);
  console.log("Dashboard transactions and embedded services passed");
}

async function services(ctx, read) {
  const { bin, data, db, origin, nativeFetch, pair } = ctx;
  const programs = {
    "9router": ["9router", "app/server.js"],
    mux: ["mux", "dist/cli/index.js"],
    bifrost: ["@maximhq/bifrost", "bin.js"],
    dario: ["@askalf/dario", "dist/cli.js"],
    openwa: ["@open-wa/wa-automate", "bin/server.js"],
    llmlingua: ["@atjsh/llmlingua-2", null],
  };
  const fixture = join(bin, "npm");
  await writeFile(
    fixture,
    "#!/usr/bin/env node\n" +
      [
        'const fs=require("node:fs"),path=require("node:path");',
        "const packages=" + JSON.stringify(Object.fromEntries(Object.values(programs))) + ";",
        "const args=process.argv.slice(2);",
        'if(args[0]==="view"){console.log("2.0.0");process.exit()}',
        "const reference=process.cwd().startsWith(" +
          JSON.stringify(process.env.DATA_DIR + "/") +
          ");",
        'if(!reference&&!args.includes("--ignore-scripts"))process.exit(4);',
        'const pkg=args[reference?1:args.indexOf("--")+1],idx=pkg.lastIndexOf("@"),name=pkg.slice(0,idx),version=pkg.endsWith("@latest")?"2.0.0":pkg.slice(idx+1);',
        "if(!Object.hasOwn(packages,name))process.exit(5);",
        'const dir=path.join("node_modules",name);fs.mkdirSync(dir,{recursive:true});',
        'fs.writeFileSync(path.join(dir,"package.json"),JSON.stringify({name,version}));',
        'if(version==="fail")process.exit(1);',
        'if(packages[name]){const file=path.join(dir,packages[name]);fs.mkdirSync(path.dirname(file),{recursive:true});fs.writeFileSync(file,"// fixture")}',
      ].join("\n"),
    { mode: 0o700 }
  );
  for (const name of [...Object.keys(programs), "cliproxy", "singbox"]) {
    const path = "services/" + name + "/";
    await pair(path + "install", "POST", 400, "{");
    await read(path + "install", "POST", 400, { version: "../bad" });
    if (name === "singbox") {
      const dir = join(data, "services/singbox");
      await mkdir(dir, { recursive: true });
      await writeFile(join(dir, "sing-box"), "fixture");
      db.prepare(
        "INSERT INTO version_manager(tool,status,installed_version) VALUES('singbox','installed','1.14.1') ON CONFLICT(tool) DO UPDATE SET installed_version='1.14.1'"
      ).run();
      assert.equal((await read(path + "update", "POST")).updated, false);
      continue;
    }
    if (name === "cliproxy") {
      const r = await nativeFetch(origin + "/api/" + path + "update", { method: "POST" });
      assert.equal(r.status, 401);
      continue;
    }
    assert.equal(process.env.PATH.split(":")[0], bin);
    const route = await import("../../src/app/api/" + path + "install/route.ts");
    const response = await route.POST(
      new Request(origin + "/api/" + path + "install", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ version: "1.0.0" }),
      })
    );
    assert.equal(response.status, 200, name + " reference install");
    const reference = await response.json();
    const installed = await read(path + "install", "POST", 200, { version: "1.0.0" });
    for (const [result, root] of [
      [reference, process.env.DATA_DIR],
      [installed, data],
    ]) {
      assert.equal(result.installPath, join(root, "services", name));
      assert.ok(Number.isInteger(result.durationMs) && result.durationMs >= 0);
      assert.equal(result.ok, true);
    }
    assert.equal(reference.installedVersion, installed.installedVersion);
    paired("POST", "/api/" + path + "install", response.status);
    assert.equal(installed.installedVersion, "1.0.0");
    const pkg = join(installed.installPath, "node_modules", programs[name][0], "package.json");
    await read(path + "install", "POST", 500, { version: "fail" });
    assert.equal(JSON.parse(await readFile(pkg, "utf8")).version, "1.0.0");
    const updated = await pair(path + "update", "POST", 200);
    assert.deepEqual(updated, { updated: true, newVersion: "2.0.0", oldVersion: "1.0.0" });
    assert.equal((await pair(path + "update", "POST", 200)).updated, false);
    for (const root of [reference.installPath, installed.installPath]) {
      assert.equal(
        JSON.parse(
          await readFile(join(root, "node_modules", programs[name][0], "package.json"), "utf8")
        ).version,
        "2.0.0"
      );
    }
  }
  await rm(fixture);
  const file = join(data, "services/dario/node_modules/@askalf/dario/dist/cli.js");
  await mkdir(join(data, "services/dario"), { recursive: true });
  await writeFile(
    file,
    'require("node:http").createServer((req,res)=>{res.setHeader("content-type","application/json");res.setHeader("set-cookie","foreign=1");res.end(JSON.stringify({method:req.method,path:req.url,cookie:!!req.headers.cookie,auth:req.headers.authorization==="Bearer "+process.env.DARIO_ADMIN_TOKEN}))}).listen(Number(process.env.DARIO_PORT),"127.0.0.1")'
  );
  await read("services/dario/start", "POST");
  try {
    const { compareService } = await import("./rust-embedded-service.mjs");
    await compareService(ctx);
  } finally {
    await read("services/dario/stop", "POST");
  }
  assert.equal(
    db.prepare("SELECT status FROM version_manager WHERE tool='dario'").get().status,
    "stopped"
  );
}
