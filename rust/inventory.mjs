// Inspect the source exports without importing route modules or starting Next.
import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { strict as assert } from "node:assert";
import ts from "typescript";

const http = new Set(["GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "HEAD"]);
function exportsOf(file) {
  const source = ts.createSourceFile(file, readFileSync(file, "utf8"), ts.ScriptTarget.Latest);
  assert.equal(source.parseDiagnostics.length, 0, file);
  const verbs = new Set();
  const add = (name) => {
    if (http.has(name)) verbs.add(name);
  };
  for (const node of source.statements) {
    if (ts.isExportDeclaration(node) && !node.isTypeOnly) {
      assert(
        node.exportClause && ts.isNamedExports(node.exportClause),
        "Resolve wildcard in " + file
      );
      for (const spec of node.exportClause.elements) if (!spec.isTypeOnly) add(spec.name.text);
    } else if (node.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword)) {
      if (ts.isFunctionDeclaration(node)) add(node.name?.text);
      if (ts.isVariableStatement(node)) {
        for (const { name } of node.declarationList.declarations) {
          if (ts.isObjectBindingPattern(name)) {
            for (const binding of name.elements) add(binding.name.text);
          } else add(name.text);
        }
      }
    }
  }
  assert(verbs.size, "No HTTP exports in " + file);
  return [...verbs].sort();
}

const files = execFileSync("git", ["ls-files", "-z", "src/app/**/route.ts", "src/app/route.ts"], {
  encoding: "utf8",
})
  .split("\0")
  .filter(Boolean);
const routes = new Set();
const rows = ["route,source,methods"];
for (const file of files) {
  const path =
    file
      .slice("src/app".length, -"/route.ts".length)
      .split("/")
      .filter((s) => !s.startsWith("("))
      .join("/") || "/";
  assert(!routes.has(path) && !file.includes(","), file);
  routes.add(path);
  rows.push([path, file, exportsOf(file).join(" ")].join(","));
}
const csv = rows.join("\n") + "\n";
if (process.argv.includes("--check")) assert.equal(csv, readFileSync("rust/routes.csv", "utf8"));
else writeFileSync("rust/routes.csv", csv);
console.log("Next.js route files:", files.length);
