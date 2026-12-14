import { comparedResponses } from "../../tests/integration/rust-evidence.mjs";
// Call the actual 3.8.56 route exports on a separate SQLite instance.
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";

export async function checkJobs({ api, base, cookie, data, refDb }) {
  const native = new DatabaseSync(join(data, "storage.sqlite"));
  const dbs = [refDb, native];
  const ids = new Map();
  const epoch = new Map();
  const binary = Buffer.from([0, 1, 127, 128, 255, 12]);
  const upload = (bytes = binary, purpose = "batch", ttl) => {
    const form = new FormData();
    form.append("file", new Blob([bytes], { type: "application/octet-stream" }), "data [1].jsonl");
    if (purpose) form.append("purpose", purpose);
    if (ttl) {
      form.append("expires_after[anchor]", "created_at");
      form.append("expires_after[seconds]", ttl);
    }
    return form;
  };
  let n = 0;
  function substitute(value, i) {
    return value.replace(/@([a-z]+)/g, (_, label) => ids.get(label)[i]);
  }
  function normalized(v, i) {
    if (typeof v === "string") {
      for (const [label, pair] of ids) v = v.replaceAll(pair[i], "@" + label);
      return v;
    }
    if (Array.isArray(v)) return v.map((x) => normalized(x, i));
    if (!v || typeof v !== "object") return v;
    const result = {};
    for (const [k, x] of Object.entries(v)) {
      if ((k.endsWith("_at") || k.endsWith("At")) && x !== null) {
        assert(Number.isInteger(x) && x > 0);
        if (k === "created_at" || k === "createdAt") assert.equal(epoch.get(v.id), x);
        result[k] =
          k === "expires_at" || k === "expiresAt" ? x - (v.created_at ?? v.createdAt) : "time";
      } else result[k] = normalized(x, i);
    }
    return result;
  }
  async function compare(method, path, body, status = 200, label) {
    const prefix = path.startsWith("/") ? "" : "v1/";
    path = path.replace(/^\//, "");
    const template = path.split("?")[0].replace(/@[a-z]+/, "[id]");
    const routes = await import("../../src/app/api/" + prefix + template + "/route.ts");
    const url = (i) => prefix + substitute(path, i);
    const opts = (i) => ({
      method,
      headers: {
        cookie,
        ...(body instanceof FormData ? {} : { "content-type": "application/json" }),
      },
      body:
        body instanceof FormData
          ? body
          : body === undefined
            ? undefined
            : substitute(JSON.stringify(body), i),
    });
    const id = substitute(path, 0).split("/")[1]?.split("?")[0];
    const want = await routes[method](new Request(base + "/api/" + url(0), opts(0)), {
      params: Promise.resolve({ id }),
    });
    const got = await api(url(1), opts(1));
    comparedResponses(want, got);
    n++;
    for (const [name, r] of [
      ["TS", want],
      ["Rust", got],
    ]) {
      if (r.status !== status)
        assert.fail(
          name + " " + method + " " + path + " " + r.status + " " + (await r.text()).slice(0, 350)
        );
    }
    for (const key of [
      "content-disposition",
      "content-type",
      "access-control-allow-methods",
      "access-control-allow-headers",
    ]) {
      assert.equal(got.headers.get(key), want.headers.get(key), method + " " + path + " " + key);
    }
    if (status === 204 || (path.endsWith("/content") && status === 200)) {
      const bytes = Buffer.from(await got.arrayBuffer());
      assert.deepEqual(bytes, Buffer.from(await want.arrayBuffer()));
      if (status === 200) assert.deepEqual(bytes, binary);
      return;
    }
    const pair = [await want.json(), await got.json()];
    if (label) {
      for (const v of pair) {
        assert.match(v.id, v.object === "file" ? /^file-[a-f0-9]{24}$/ : /^batch_[a-f0-9]{24}$/);
        epoch.set(v.id, v.created_at);
      }
      ids.set(
        label,
        pair.map((v) => v.id)
      );
    }
    assert.deepEqual(normalized(pair[1], 1), normalized(pair[0], 0), method + " " + path);
    return pair[1];
  }
  try {
    for (const route of ["files", "batches"]) {
      assert.equal((await api("v1/" + route)).status, 401);
      await compare("OPTIONS", route, undefined, 204);
      await compare("GET", route);
    }
    for (const limit of ["0", "-1", "1e2", "10001", ""])
      await compare("GET", "files?limit=" + limit, undefined, 400);
    for (const limit of ["0", "101", "one"])
      await compare("GET", "batches?limit=" + limit, undefined, 400);
    await compare("POST", "files", upload(binary, ""), 400);
    const input = await compare("POST", "files", upload(), 200, "input");
    assert.equal(input.expires_at - input.created_at, 2592000);
    await compare("OPTIONS", "files/@input", undefined, 204);
    await compare("OPTIONS", "files/@input/content", undefined, 204);
    await compare("GET", "files/@input");
    await compare("GET", "files/@input/content");
    await compare("GET", "/files/@input/content");
    await compare("GET", "/files?limit=2");
    await compare("GET", "/files?limit=bad", undefined, 400);
    await compare("POST", "files", upload(binary, "assistants", "3600"), 200, "other");
    await compare("GET", "files?purpose=assistants");
    await compare("GET", "files?purpose=batch&order=asc&limit=1");
    await compare("GET", "files?purpose=batch&after=@input");
    await compare("DELETE", "files/@other");
    await compare("GET", "files/@other", undefined, 404);
    await compare("GET", "files/@other/content", undefined, 404);
    const config = {
      input_file_id: "@input",
      endpoint: "/v1/chat/completions",
      completion_window: "24h",
      metadata: { name: "test" },
      output_expires_after: { anchor: "created_at", seconds: 7200 },
    };
    for (const invalid of [
      {},
      { ...config, input_file_id: "missing" },
      { ...config, endpoint: "/v1/not-real" },
      { ...config, metadata: { key: 1 } },
      { ...config, output_expires_after: { anchor: "wrong", seconds: 30 } },
    ]) {
      await compare("POST", "batches", invalid, 400);
    }
    await compare("POST", "batches", config, 200, "first");
    await compare("OPTIONS", "batches/@first", undefined, 204);
    await compare("OPTIONS", "batches/@first/cancel", undefined, 204);
    await compare("OPTIONS", "batches/delete-completed", undefined, 204);
    await compare("GET", "batches/@first");
    await compare("GET", "/batches/@first");
    await compare("GET", "/batches");
    await compare("GET", "/batches?limit=0");
    await compare("GET", "/batches?limit=bad", undefined, 400);
    await compare("GET", "batches?limit=1");
    await compare("GET", "batches?after=@first");
    await compare("DELETE", "batches/@first", undefined, 409);
    await compare("POST", "batches/@first/cancel");
    await compare("POST", "batches/@first/cancel");
    await compare("POST", "batches", config, 200, "second");
    for (const [i, db] of dbs.entries()) {
      db.prepare("UPDATE batches SET status='cancelled',cancelled_at=unixepoch() WHERE id=?").run(
        ids.get("first")[i]
      );
      db.prepare("UPDATE batches SET status='completed',completed_at=unixepoch() WHERE id=?").run(
        ids.get("second")[i]
      );
    }
    await compare("POST", "batches/@first/cancel", undefined, 400);
    await compare("DELETE", "batches/@first");
    await compare("GET", "/batches/@first", undefined, 404);
    await compare("GET", "files/@input/content");
    await compare("GET", "batches/@first", undefined, 404);
    const result = await compare("DELETE", "batches/delete-completed");
    assert.equal(result.deletedFiles, 1);
    await compare("GET", "files/@input", undefined, 404);
    await compare("GET", "/files/@input/content", undefined, 404);
    await compare("DELETE", "batches/delete-completed");
    console.log(n, "file and batch responses match TypeScript");
  } finally {
    native.close();
  }
}
