// Snapshot only data. The native runtime has no Node or Zod dependency.
import { readFileSync, writeFileSync } from "node:fs";
import assert from "node:assert/strict";
import ts from "typescript";
import { z } from "zod";
import { MCP_TOOLS } from "../open-sse/mcp-server/schemas/tools.ts";
import { zodToTsSignature } from "../open-sse/mcp-server/toolSearch/signature.ts";
// Only advertise tools that have a native implementation and permission checks.
const implemented = [
  "omniroute_tool_search",
  "omniroute_x_search",
  "omniroute_pick_fastest_model",
  "omniroute_create_combo",
  "omniroute_agent_skills_list",
  "omniroute_agent_skills_get",
  "omniroute_agent_skills_coverage",
  "omniroute_radar_catalog",
  "omniroute_db_health_check",
  "omniroute_web_fetch",
  "omniroute_compression_status",
  "omniroute_compression_configure",
  "omniroute_list_compression_combos",
  "omniroute_set_compression_engine",
  "omniroute_compression_combo_stats",
  "omniroute_oneproxy_fetch",
  "omniroute_oneproxy_rotate",
  "omniroute_oneproxy_stats",
  "omniroute_get_health",
  "omniroute_list_combos",
  "omniroute_get_combo_metrics",
  "omniroute_switch_combo",
  "omniroute_check_quota",
  "omniroute_route_request",
  "omniroute_cost_report",
  "omniroute_list_models_catalog",
  "omniroute_web_search",
  "omniroute_simulate_route",
  "omniroute_set_budget_guard",
  "omniroute_set_routing_strategy",
  "omniroute_set_resilience_profile",
  "omniroute_test_combo",
  "omniroute_get_provider_metrics",
  "omniroute_best_combo_for_task",
  "omniroute_explain_route",
  "omniroute_get_session_snapshot",
  "omniroute_sync_pricing",
  "omniroute_cache_stats",
  "omniroute_cache_flush",
  "omniroute_ccr_store",
  "omniroute_ccr_retrieve",
  "omniroute_ccr_inspect",
  "omniroute_ccr_list",
  "omniroute_ccr_delete",
  "omniroute_ccr_stats",
];
const supported = MCP_TOOLS.filter((t) => implemented.includes(t.name));
assert.equal(supported.length, implemented.length);
const signatures = Object.fromEntries(
  supported.map((t) => [t.name, zodToTsSignature(t.name, t.inputSchema)])
);
const catalog = supported.map(({ outputSchema, inputSchema, ...meta }) => ({
  ...meta,
  inputSchema: z.toJSONSchema(inputSchema, { io: "input" }),
}));
const memoryType = z.enum(["factual", "episodic", "procedural", "semantic"]);
const apiKeyId = z.string().min(1),
  sessionId = z.string().optional(),
  limit = z.number().int().positive().max(100).optional();
const record = z.record(z.string(), z.unknown());
for (const [name, scope, description, properties] of [
  [
    "memory_search",
    "read:memory",
    "Search a key's memories within a token budget",
    {
      apiKeyId,
      type: memoryType.optional(),
      query: z.string().optional(),
      maxTokens: z.number().int().positive().max(8000).optional(),
      limit,
    },
  ],
  [
    "memory_add",
    "write:memory",
    "Add a memory for a key",
    {
      apiKeyId,
      sessionId,
      type: memoryType,
      key: z.string().min(1),
      content: z.string().min(1),
      metadata: record.optional(),
    },
  ],
  [
    "memory_clear",
    "write:memory",
    "Clear memories for a key, optionally filtered by age and type",
    { apiKeyId, type: memoryType.optional(), olderThan: z.string().optional() },
  ],
  [
    "skills_list",
    "read:skills",
    "List registered skills",
    { apiKeyId: apiKeyId.optional(), name: z.string().optional(), enabled: z.boolean().optional() },
  ],
  [
    "skills_enable",
    "write:skills",
    "Enable or disable an installed skill",
    { apiKeyId, skillId: z.string().min(1), enabled: z.boolean() },
  ],
  [
    "skills_execute",
    "execute:skills",
    "Run an installed skill",
    { apiKeyId, skillName: z.string().min(1), input: record, sessionId },
  ],
  [
    "skills_executions",
    "read:skills",
    "List execution summaries",
    { apiKeyId: apiKeyId.optional(), limit },
  ],
])
  catalog.push({
    name: "omniroute_" + name,
    description,
    scopes: [scope],
    inputSchema: z.toJSONSchema(z.object(properties), { io: "input" }),
  });
for (const t of catalog) delete t.inputSchema.$schema;
function literal(node) {
  if (ts.isSatisfiesExpression(node)) return literal(node.expression);
  if (ts.isObjectLiteralExpression(node))
    return Object.fromEntries(node.properties.map((p) => [p.name.text, literal(p.initializer)]));
  if (ts.isArrayLiteralExpression(node)) return node.elements.map(literal);
  if (node.kind === ts.SyntaxKind.TrueKeyword) return true;
  if (node.kind === ts.SyntaxKind.FalseKeyword) return false;
  if (ts.isNumericLiteral(node)) return Number(node.text);
  if (ts.isStringLiteral(node)) return node.text;
  throw new Error("Expected static configuration: " + node.getText());
}
const source = readFileSync(
  new URL("../open-sse/mcp-server/tools/advancedTools.ts", import.meta.url),
  "utf8"
);
const toolSource = ts.createSourceFile("tools.ts", source, ts.ScriptTarget.Latest, true);
const config = {};
for (const s of toolSource.statements)
  if (ts.isVariableStatement(s))
    for (const d of s.declarationList.declarations)
      if (["RESILIENCE_PROFILES", "TASK_FITNESS"].includes(d.name.text))
        config[d.name.text] = literal(d.initializer);
assert.equal(Object.keys(config).length, 2);
const output = new URL("./mcp-catalog.json", import.meta.url);
const data = JSON.stringify({ catalog, signatures, ...config }, null, 2) + "\n";
if (process.argv.includes("--check"))
  assert.deepEqual(JSON.parse(data), JSON.parse(readFileSync(output, "utf8")));
else writeFileSync(output, data);
