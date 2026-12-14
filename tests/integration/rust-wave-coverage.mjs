// Compare the checked-in method inventory with a previous commit. Record only
// method, normalized route and response status. Never persist URLs or headers.
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";

function routes(csv) {
  return csv
    .trim()
    .split("\n")
    .slice(1)
    .flatMap((line) => {
      const [route, , registered] = line.split(",");
      return registered
        .split(" ")
        .filter(Boolean)
        .map((verb) => verb + " " + route);
    });
}
function template(label) {
  const parts = label.split("/");
  return {
    label,
    score: parts.reduce((n, p) => n + Number(!p.startsWith("[")), 0),
    match(path) {
      const values = path.split("/");
      for (let j = 0; j < parts.length; j++) {
        const p = parts[j];
        if (p.startsWith("[[...")) return true;
        if (p.startsWith("[...")) return Boolean(values[j]);
        if (!values[j] || (!p.startsWith("[") && p !== values[j])) return false;
      }
      return parts.length === values.length;
    },
  };
}
function inventory(revision) {
  assert.match(revision, /^[a-f0-9]{7,40}$/i, "Coverage revision must be a commit hash");
  return routes(
    execFileSync("git", ["show", revision + ":rust/methods.csv"], { encoding: "utf8" })
  );
}
export function coverage(base, end) {
  const old = new Set(inventory(base));
  const current = routes(readFileSync("rust/methods.csv", "utf8"));
  const patterns = current.map(template).sort((a, b) => b.score - a.score);
  // Select the historical batch, but always match actual requests against today's router.
  const batch = end ? inventory(end) : current;
  const statuses = new Map(batch.filter((k) => !old.has(k)).map((k) => [k, new Set()]));
  const paired = new Map();
  const removed = [...new Set([...old, ...batch])].filter((k) => !current.includes(k));
  return {
    record(method, path, status) {
      const found = patterns.find((p) => p.match(method + " " + path));
      if (found) statuses.get(found.label)?.add(status);
    },
    paired(method, path, status) {
      const label = method + " /api/" + path;
      if (!statuses.has(label)) return;
      if (!paired.has(label)) paired.set(label, new Set());
      paired.get(label).add(status);
    },
    csv() {
      const codes = (values) => [...(values || [])].sort().join(" ");
      const lines = ["route,method,rust_status,paired_status"];
      for (const [label, observed] of statuses) {
        const [verb, route] = label.split(" ");
        lines.push([route, verb, codes(observed), codes(paired.get(label))].join(","));
      }
      return lines.join("\n") + "\n";
    },
    report() {
      const groups = { success: [], redirect: [], errorsOnly: [], unseen: [] };
      for (const [method, codes] of statuses) {
        const best = Math.min(...codes);
        const bucket = !codes.size
          ? "unseen"
          : best < 300
            ? "success"
            : best < 400
              ? "redirect"
              : "errorsOnly";
        groups[bucket].push(method);
      }
      console.log(
        "Method coverage",
        JSON.stringify({
          base,
          end,
          added: statuses.size,
          removed,
          ...groups,
          success: groups.success.length,
        })
      );
      assert.deepEqual(removed, [], "previously registered methods disappeared");
      assert.deepEqual(groups.unseen, [], "new methods without a request");
    },
  };
}
