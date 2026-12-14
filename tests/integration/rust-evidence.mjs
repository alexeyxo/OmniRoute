// Preload in the isolated integration suites. Store registry labels and numeric
// statuses only. A successful fetch alone never counts as a TypeScript comparison.
import { readFileSync, writeFileSync } from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import childProcess from "node:child_process";
import { basename } from "node:path";
import assert from "node:assert/strict";

export function registry() {
  return readFileSync("rust/methods.csv", "utf8")
    .trim()
    .split("\n")
    .slice(1)
    .map((line) => {
      const [route, , registered] = line.split(",");
      const parts = route.split("/").slice(1);
      const pattern = parts
        .map((p) =>
          p.startsWith("[[...")
            ? "(?:/.*)?"
            : p.startsWith("[...")
              ? "/.+"
              : p.startsWith("[")
                ? "/[^/]+"
                : "/" + p.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")
        )
        .join("");
      return {
        route,
        verbs: registered.split(" ").filter(Boolean),
        regex: new RegExp("^" + pattern + "$"),
        rank:
          parts
            .map((p) =>
              p.startsWith("[[...")
                ? "0"
                : p.startsWith("[...")
                  ? "1"
                  : p.startsWith("[")
                    ? "2"
                    : "3"
            )
            .join("") + "4",
      };
    })
    .sort((a, b) => b.rank.localeCompare(a.rank));
}

const output = process.env.RUST_EVIDENCE;
const rows = new Set();
const routes = output ? registry() : [];
export function paired(method, path, status, kind = "paired") {
  if (!output) return;
  const route = path.split("?")[0];
  if (!routes.some((r) => r.route === route && r.verbs.includes(method))) return;
  rows.add([route, method, status, kind].join(","));
}

// Called only from comparison helpers. Failed suites do not publish evidence.
const responses = new WeakMap();
export function comparedResponses(reference, native) {
  if (!output) return;
  const observed = responses.get(native);
  if (!observed || reference.status !== native.status) return;
  paired(observed.method, observed.route, native.status);
}
const origins = new Set();
export function trackRust(origin) {
  if (output) origins.add(origin);
}
if (output) {
  const spawn = childProcess.spawn;
  childProcess.spawn = function (file, ...args) {
    const child = spawn(file, ...args);
    if (["omniroute", "routes"].includes(basename(file))) {
      const port = args.at(-1)?.env?.API_PORT;
      if (Number(port) > 0) {
        const known = "http://127.0.0.1:" + port;
        origins.add(known);
        child.once("exit", () => origins.delete(known));
      }
      const detect = (buf) => {
        const origin = String(buf).match(/^OmniRoute (http:\/\/127\.0\.0\.1:\d+)\/dashboard/m)?.[1];
        if (origin) {
          origins.add(origin);
          child.stdout.off("data", detect);
          child.once("exit", () => origins.delete(origin));
        }
      };
      child.stdout?.on("data", detect);
    }
    return child;
  };
  syncBuiltinESMExports();
  const original = globalThis.fetch;
  globalThis.fetch = async function (input, init) {
    const response = await original(input, init);
    const url = new URL(input.url ?? input);
    if (!response.redirected && origins.has(url.origin)) {
      const method = (init?.method ?? input.method ?? "GET").toUpperCase();
      const found = routes.find((row) => row.regex.test(url.pathname));
      if (
        found?.verbs.includes(method) &&
        !found.route.includes("omnirouteApiCatchAll") &&
        !found.route.includes("omnirouteCatchAll")
      ) {
        rows.add([found.route, method, response.status, "observed"].join(","));
        responses.set(response, { method, route: found.route });
      }
    }
    return response;
  };
  process.on("exit", (code) => {
    if (code === 0) {
      assert.ok(rows.size, "No Rust requests captured");
      writeFileSync(output, [...rows].sort().join("\n") + "\n");
    }
  });
}

// Some reference imports wrap fetch and replace JSON Responses. Keep the original
// identity for loopback requests so only the exact compared response is credited.
const captured = globalThis.fetch;
export const nativeRequest = (...args) => (output ? captured : globalThis.fetch)(...args);
