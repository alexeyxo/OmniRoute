// Compare scenario outcomes, independent of timestamps, generated IDs, and
// machine-specific paths. Additional top-level fields still fail the HTTP check.
import assert from "node:assert/strict";

const select = (fields) => (v) =>
  Object.fromEntries(
    fields.split(" ").map((k) => {
      assert(Object.hasOwn(v, k), "Missing contract field " + k);
      return [k, v[k]];
    })
  );
const list = (key, fields) => (v) => v[key].map(select(fields));
const timestamp = (value) => {
  assert(Number.isFinite(Date.parse(value)), "Expected a valid timestamp");
  return true;
};
const proxy = select("name type host port username password status source family rotatingEgress");
const node = (v) => select("name type prefix apiType baseUrl")(v.node);
const connection = (v) =>
  select("authType name priority isActive rateLimitProtection")(v.connection);
const combo = select("name models strategy config isHidden sortOrder version");
const limits = (v) => v.limits.maxActiveKeys;
const agent = select("name description version capabilities skills");
const projections = {
  "GET /api/cli-tools/status": (v) =>
    Object.fromEntries(
      Object.entries(v).map(([tool, entry]) => [
        tool,
        {
          installed: entry.installed,
          runnable: entry.runnable,
          command: entry.command,
          reason: entry.reason,
          configStatus: entry.configStatus,
        },
      ])
    ),
  "GET /api/pricing/models": (v) =>
    Object.fromEntries(
      Object.entries(v).map(([key, row]) => [
        key,
        { ...row, models: row.models.toSorted((a, b) => a.id.localeCompare(b.id)) },
      ])
    ),
  "GET /api/system/metrics": (v) => [
    v.host.platform,
    v.host.cpuCount,
    v.host.memory.totalBytes,
    v.process.pid > 0,
    v.process.uptimeSeconds >= 0,
  ],
  "GET /api/system/version": (v) => [
    v.current.split("-")[0],
    v.channel,
    v.releaseChannel,
    v.restartRequired,
    v.autoUpdateSupported,
  ],
  "GET /api/agent-skills": select("skills count"),
  "PUT /api/settings/proxy": (v) => select("providers combos keys")(v),

  "GET /.well-known/agent.json": agent,
  "GET /.well-known/agent-card.json": agent,
  "GET /api/a2a/status": select("status online enabled skills"),
  "DELETE /api/acp/agents": (v) => [v.removed, v.agents.some((a) => a.id === v.removed)],
  "GET /api/admin/concurrency": select(
    "rateLimits comboQueues semaphores adaptiveConnectionLimits"
  ),
  "GET /api/analytics/diversity": select("score providers totalRequests ttlMs windowSize"),
  "GET /api/auth/csrf": (v) => {
    assert(typeof v.token === "string" && v.token.length >= 32);
    assert(Date.parse(v.expiresAt) > Date.now());
    return [v.token.length, timestamp(v.expiresAt)];
  },
  "GET /api/cache": select("trend idempotency config"),
  "GET /api/cache/entries": (v) => v.entries,
  "GET /api/cache/stats": select("size bytes hits misses evictions hitRate"),
  "GET /api/cli-tools/backups": (v) => v.backups,
  "GET /api/cli-tools/openclaw/auto-order": select("provider source"),
  "GET /api/cli-tools/runtime/[toolId]": select(
    "installed runnable command requiresBinary runtimeMode toolId"
  ),
  "POST /api/combos": combo,
  "PUT /api/combos/[id]": (v) => [combo(v), v.description],
  "GET /api/combos/builder/options": select(
    "schemaVersion providers comboRefs staleComboRefs hiddenComboRefs"
  ),
  "GET /api/combos/export": (v) => v.combos,
  "POST /api/combos/test": select("comboName strategy testMode resolvedBy resolvedByTarget"),
  "GET /api/context/combos": list(
    "combos",
    "id name description pipeline languagePacks outputMode outputModeIntensity outputStyles isDefault"
  ),
  "GET /api/db/health": select("isHealthy issues repairedCount backupCreated autoRepair"),
  "GET /api/free-tier/summary": select(
    "steadyRecurringTokens steadyWithRecurringCreditsTokens firstMonthRealisticTokens"
  ),
  "GET /api/health/ping": (v) => [
    v.status,
    timestamp(v.timestamp),
    Number.isFinite(v.latencyMs) && v.latencyMs >= 0,
  ],
  "GET /api/jobs": list("data", "id type cron intervalMs enabled envFlag config"),
  "GET /api/keys": (v) => [v.total, v.allowKeyReveal, v.keys.map((k) => k.name)],
  "GET /api/keys/[id]": select(
    "name allowedModels noLog scopes allowedCombos streamDefaultMode cacheDefaultMode codexServiceMode catalogScope sharedQuotaProviders"
  ),
  "GET /api/keys/[id]/devices": select("name count devices"),
  "GET /api/mcp/status": select("status online enabled transport scopesEnforced httpTransport"),
  "GET /api/memory/engine-status": select("embedding qdrant rerank"),
  "POST /api/model-combo-mappings": (v) =>
    select("pattern priority enabled description")(v.mapping),
  "GET /api/monitoring/compression": (v) => v.compression,
  "GET /api/monitoring/health": select(
    "status activeConnections connectionHealth localProviders rateLimitStatus lockouts quotaMonitor"
  ),
  "DELETE /api/monitoring/health": (v) => v.success,
  "GET /api/monitoring/model-health": select("providers summary"),
  "GET /api/network/info": (v) => [
    new URL(v.localUrl).pathname,
    v.lanUrls.map((u) => new URL(u).pathname),
  ],
  "GET /api/omniroute/status": select(
    "liveRequestExecuted gateway catalog providers pools quotaMonitoring usage budgets"
  ),
  "POST /api/provider-nodes": node,
  "PUT /api/provider-nodes/[id]": node,
  "GET /api/provider-stats": select("providers models comboMetrics telemetry toolLatency"),
  "POST /api/providers": (v) => select("name authType priority")(v.connection),
  "PUT /api/providers/[id]": connection,
  "PATCH /api/providers/[id]": connection,
  "GET /api/providers/expiration": (v) => v.list,
  "GET /api/providers/health-autopilot": select("status providers"),
  "POST /api/providers/test-batch": select("mode summary"),
  "GET /api/quota/groups": list("groups", "id name"),
  "POST /api/rate-limits": select("success enabled"),
  "GET /api/resilience/connections": select("connections meta"),
  "GET /api/resilience/cooldowns": (v) => v.connections,
  "POST /api/resilience/reset": select("ok resetCount"),
  "GET /api/settings": (v) => [
    select("requireLogin setupComplete")(v),
    /^(next|rust):.+/.test(v.codex_catalog_revalidated_version),
    v.codexConnectionDefaultsMigrationV1.legacyFastEnabled,
    v.codexConnectionDefaultsMigrationV1.updatedConnectionIds,
    timestamp(v.provider_limits_auto_sync_last_run),
  ],
  "GET /api/settings/cache-metrics": ({ lastUpdated, ...totals }) => [
    timestamp(lastUpdated),
    totals,
  ],
  "GET /api/settings/combo-defaults": select("comboDefaults providerOverrides"),
  "GET /api/settings/database": select("logs backup cache retention aggregation optimization"),
  "GET /api/settings/export-json": select(
    "providerConnections providerNodes combos apiKeys teams apiKeyBillingTeamHistory"
  ),
  "GET /api/settings/require-login": select(
    "authenticated requireLogin hasPassword setupComplete oidcEnabled oidcDisablePasswordLogin passkeyAvailable passwordLoginAllowed"
  ),
  "GET /api/skills": (v) => [
    select("total page limit totalPages provider popularDefaults")(v),
    list("data", "name version description enabled")(v),
  ],
  "POST /api/skills/install": (v) => [v.success, Boolean(v.id)],
  "GET /api/storage/health": select(
    "driver backupCount retentionDays tableMaxRows backupRetention"
  ),
  "GET /api/telemetry/summary": select(
    "count avg p50 p95 p99 phaseBreakdown totalRequests avgLatencyMs sessions quotaMonitor activeConnections errorRate"
  ),
  "GET /api/usage/analytics": select(
    "dailyTrend byModel byProvider byApiKey byAccount byServiceTier weeklyPattern weeklyTokens weeklyCounts dailyByModel modelNames errorBreakdown range hasUtcRollups includesFlatRateEstimates"
  ),
  "GET /api/usage/availability": (v) => [timestamp(v.generatedAt), v.connections],
  "GET /api/usage/cache-health": select(
    "cacheWrite5mTotal cacheWrite1hTotal cacheWriteUnknownTotal cacheWriteUnreportedCalls cacheWriteInvalidCalls totalCalls cacheReadTotal cacheWriteTotal"
  ),
  "GET /api/usage/combo-forecast": select("timeRange horizon method combos"),
  "GET /api/usage/combo-health-autopilot": select("status timeRange horizon summary combos"),
  "GET /api/usage/combo-health-dashboard": select("health errors"),
  "GET /api/usage/combo-scoring-inspector": select("timeRange horizon method combos"),
  "GET /api/usage/history": select(
    "estimated unknownEvidence totalRequests totalPromptTokens totalCompletionTokens totalCachedInputTokens totalCachedInputTokensComplete totalCost byProvider byModel byApiKey byAccount"
  ),
  "GET /api/usage/model-latency-stats": select("entries windowHours"),
  "GET /api/usage/provider-limits": (v) => [
    v.caches,
    v.intervalMinutes,
    timestamp(v.lastAutoSyncAt),
  ],
  "GET /api/usage/quota": (v) => v.providers,
  "PUT /api/v1/accounts/[id]/limits": limits,
  "PUT /api/v1/providers/[provider]/limits": limits,
  "POST /api/v1/api/chat": select("object choices"),
  "POST /api/v1/completions": select("object model choices"),
  "POST /api/v1/embeddings": select("object data usage"),
  "POST /api/v1/messages": select("type role model content stop_reason"),
  "GET /api/v1/quotas/check": (v) => [v.allowed, v.accountId, v.provider, timestamp(v.checkedAt)],
  "POST /api/v1/registered-keys": (v) => [v.name, Boolean(v.keyId), Boolean(v.key), v.warning],
  "POST /api/v1/registered-keys/[id]/revoke": (v) => v.success,
  "GET /api/version-manager/status": (v) =>
    v.map(select("tool status port autoUpdate autoStart healthStatus")),
  "POST /api/webhooks": (v) => select("url events enabled description failure_count")(v.webhook),
};
for (const base of ["/api/settings/proxies", "/api/v1/management/proxies"]) {
  projections["GET " + base] = (v) => v.items.map(proxy);
  projections["PATCH " + base] = projections["POST " + base] = proxy;
  projections["PUT " + base + "/assignments"] = (v) => [
    v.success,
    v.assignment.scope,
    Boolean(v.assignment.proxyId),
    Boolean(v.assignment.scopeId),
  ];
}
export default projections;
