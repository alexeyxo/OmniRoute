import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { paired } from "./rust-evidence.mjs";

export async function compareService({ nativeFetch, origin, cookie, call }) {
  const { registerSupervisor, unregisterSupervisor } =
    await import("../../src/lib/services/registry.ts");
  const { getOrCreateApiKey } = await import("../../src/lib/services/apiKey.ts");
  const embed =
    await import("../../src/app/(dashboard)/dashboard/providers/services/[name]/embed/[[...path]]/route.ts");
  const key = await getOrCreateApiKey("dario");
  const server = createServer((req, res) => {
    res.setHeader("content-type", "application/json");
    res.setHeader("set-cookie", "foreign=1");
    res.end(
      JSON.stringify({
        method: req.method,
        path: req.url,
        cookie: !!req.headers.cookie,
        auth: req.headers.authorization === "Bearer " + key,
      })
    );
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const { port } = server.address();
  const prev = { DARIO_PORT: process.env.DARIO_PORT, DARIO_HOST: process.env.DARIO_HOST };
  Object.assign(process.env, { DARIO_PORT: String(port), DARIO_HOST: "127.0.0.1" });
  registerSupervisor({ getStatus: () => ({ tool: "dario", port, state: "running" }) });
  try {
    for (const method of ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"]) {
      const path = "/dashboard/providers/services/dario/embed/fixture/foo?x=1";
      const headers = { cookie };
      const ts = await embed[method](new Request(origin + path, { method, headers }), {
        params: Promise.resolve({ name: "dario", path: ["fixture", "foo"] }),
      });
      const rs = await nativeFetch(origin + path, { method, headers });
      for (const resp of [ts, rs]) {
        assert.equal(resp.status, 200, method);
        assert.equal(resp.headers.get("set-cookie"), null);
        if (method === "HEAD") assert.equal(await resp.text(), "");
        else
          assert.deepEqual(await resp.json(), {
            method,
            path: "/fixture/foo?x=1",
            cookie: false,
            auth: true,
          });
      }
      paired(method, "/dashboard/providers/services/[name]/embed/[[...path]]", rs.status);
    }
    for (const [part, method, query = "", body] of [
      ["accounts", "GET"],
      ["accounts", "DELETE", "?alias=demo"],
      ["login-start", "POST", "", { alias: "test" }],
      ["login-complete", "POST", "", { alias: "test", code: "synthetic" }],
    ]) {
      const path = "services/dario/admin/" + part;
      const route = await import("../../src/app/api/" + path + "/route.ts");
      const ts = await route[method](
        new Request(origin + "/api/" + path + query, {
          method,
          headers: { cookie, "content-type": "application/json" },
          body: JSON.stringify(body),
        })
      );
      const rs = await call(path + query, method, body);
      for (const resp of [ts, rs]) {
        assert.equal(resp.status, 200, path);
        assert.deepEqual(await resp.json(), {
          method,
          path: "/admin/" + part.replace("-", "/") + (query ? "/demo" : ""),
          cookie: false,
          auth: true,
        });
      }
      paired(method, "/api/" + path, rs.status);
    }
  } finally {
    unregisterSupervisor("dario");
    for (const [k, v] of Object.entries(prev))
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    server.closeAllConnections();
    server.close();
  }
}
