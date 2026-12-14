// Only preloaded by the standalone TypeScript child. No requests to real providers.
const realFetch = global.fetch;
const target = process.env.FIXTURE_ORIGIN;
if (!/^http:\/\/127\.0\.0\.1:\d+$/.test(target)) throw Error("Missing local test server");
global.fetch = async function (input, init) {
  const url = new URL(input.url ?? input);
  if (
    process.env.PAIRED_TEST === "1" &&
    process.env.CLIPROXYAPI_PORT &&
    url.origin === "http://127.0.0.1:" + process.env.CLIPROXYAPI_PORT &&
    url.pathname === "/healthz"
  )
    return realFetch(input, init);
  if (
    process.env.HEADROOM_TEST_ORIGIN &&
    url.origin === process.env.HEADROOM_TEST_ORIGIN &&
    url.hostname === "127.0.0.1"
  )
    return realFetch(input, init);
  if (url.origin === target || url.origin === "http://127.0.0.1:" + process.env.PORT)
    return realFetch(input, init);
  if (url.origin === "http://localhost:" + process.env.PORT)
    return realFetch("http://127.0.0.1:" + process.env.PORT + url.pathname + url.search, init);
  if (
    process.env.OFFLINE_RELEASES === "1" &&
    (url.hostname === "registry.npmjs.org" || url.pathname.endsWith("/releases/latest"))
  )
    return new Response("offline", { status: 503 });
  const req = new Request(input, init);
  // Forward the synthetic body to the fixture. Keep all authentication headers local.
  return realFetch(target + "/fixture/" + url.host + url.pathname, {
    method: req.method,
    body: ["GET", "HEAD"].includes(req.method) ? undefined : await req.arrayBuffer(),
  });
};
// Keep the test double in place when the TS runtime installs its own dispatcher.
const { AsyncLocalStorage } = require("node:async_hooks");
globalThis[Symbol.for("omniroute.proxyFetch.state")] = {
  originalFetch: global.fetch,
  proxyContext: new AsyncLocalStorage(),
  isPatched: true,
};
// The bundled undici client bypasses fetch. Substitute only its fixed IP
// service URL while loading the disposable Next server's chunks.
if (process.env.PAIRED_TEST === "1") {
  const Module = require("node:module");
  const fs = require("node:fs");
  const load = Module._extensions[".js"];
  Module._extensions[".js"] = (mod, file) => {
    if (file.includes("/.next/server/chunks/")) {
      const src = fs.readFileSync(file, "utf8");
      const ip = "https://api.ipify.org?format=json";
      if (src.includes(ip))
        return mod._compile(src.replaceAll(ip, target + "/fixture/api.ipify.org/"), file);
    }
    return load(mod, file);
  };
}
