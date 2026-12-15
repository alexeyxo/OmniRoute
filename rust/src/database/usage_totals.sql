-- A connection-local view keeps SQLite exports free of executable views.
CREATE TEMP VIEW IF NOT EXISTS native_usage_totals AS
  SELECT u.timestamp,u.provider,u.model,u.connection_id,u.api_key_id,u.api_key_name,
    u.service_tier,u.success,u.error_code,1 AS requests,u.tokens_input,u.tokens_output,
    u.tokens_cache_read,u.tokens_cache_creation,u.tokens_reasoning,
    u.tokens_cache_read IS NULL AS cache_missing,n.cost,
    coalesce(u.provider_cost_usd,u.calculated_cost_usd,n.cost) AS charged,
    coalesce(u.calculated_cost_usd,u.provider_cost_usd,n.cost) AS list_price,
    u.latency_ms,u.timestamp AS first_request,u.timestamp AS last_request
  FROM usage_history u LEFT JOIN native_cost n ON n.usage_id=u.id
  UNION ALL
  SELECT timestamp,provider,model,connection_id,api_key_id,api_key_name,
    service_tier,success,error_code,requests,tokens_input,tokens_output,
    tokens_cache_read,tokens_cache_creation,tokens_reasoning,
    cache_missing,cost,charged,list_price,latency_ms,first_request,last_request
  FROM native_usage_rollup;
