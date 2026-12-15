INSERT INTO native_usage_rollup
SELECT strftime(?1,timestamp),
       json_array(provider,model,connection_id,api_key_id,api_key_name,service_tier,
                  success,error_code,charged IS NULL,tokens_cache_read IS NULL),
       provider,model,connection_id,api_key_id,api_key_name,service_tier,success,error_code,
       count(*),sum(tokens_input),sum(tokens_output),sum(tokens_cache_read),
       sum(tokens_cache_creation),sum(tokens_reasoning),sum(tokens_cache_read IS NULL),
       sum(cost),sum(charged),sum(list_price),sum(latency_ms),min(timestamp),max(timestamp)
FROM temp.expired_usage
GROUP BY 1,2
ON CONFLICT(timestamp,dimensions) DO UPDATE SET
  requests=requests+excluded.requests,
  tokens_input=coalesce(tokens_input,0)+coalesce(excluded.tokens_input,0),
  tokens_output=coalesce(tokens_output,0)+coalesce(excluded.tokens_output,0),
  tokens_cache_read=CASE WHEN cache_missing=0 THEN tokens_cache_read+excluded.tokens_cache_read END,
  tokens_cache_creation=coalesce(tokens_cache_creation,0)+coalesce(excluded.tokens_cache_creation,0),
  tokens_reasoning=coalesce(tokens_reasoning,0)+coalesce(excluded.tokens_reasoning,0),
  cache_missing=cache_missing+excluded.cache_missing,
  cost=coalesce(cost,0)+coalesce(excluded.cost,0),
  charged=charged+excluded.charged,
  list_price=list_price+excluded.list_price,
  latency_ms=coalesce(latency_ms,0)+coalesce(excluded.latency_ms,0),
  first_request=min(first_request,excluded.first_request),
  last_request=max(last_request,excluded.last_request);
