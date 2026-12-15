-- Combine shapes once per group and transaction. Existing shape counters
-- (including imported ones) remain part of the pricing evidence.
INSERT INTO daily_team_usage_summary (
 team_id,api_key_id,api_key_name,provider,model,service_tier,date,
 total_requests,successful_requests,total_input_tokens,total_output_tokens,
 total_cache_read_tokens,total_cache_creation_tokens,total_reasoning_tokens,
 successful_input_tokens,successful_output_tokens,successful_cache_read_tokens,
 successful_cache_creation_tokens,successful_reasoning_tokens,
 token_shapes_json,successful_token_shapes_json
)
SELECT team,key_id,max(name),p,m,tier,day,
 sum(n),sum(ok),sum(i*n),sum(o*n),sum(r*n),sum(c*n),sum(t*n),
 sum(i*ok),sum(o*ok),sum(r*ok),sum(c*ok),sum(t*ok),
 json_group_object(shape,n),json_group_object(shape,ok) FILTER (WHERE ok>0)
FROM (
 SELECT billing_team_id team,coalesce(nullif(api_key_id,''),'unknown') key_id,max(api_key_name) name,
   coalesce(nullif(lower(provider),''),'__unknown_provider__') p,
   coalesce(nullif(lower(model),''),'__unknown_model__') m,
   coalesce(nullif(service_tier,''),'standard') tier,date(timestamp) day,
   json_array(i,o,r,c,t,provider_cost_usd,calculated_cost_usd,NULL,NULL) shape,
   i,o,r,c,t,count(*) n,sum(success IS 1) ok
 FROM (
   SELECT *,coalesce(tokens_input,0) i,coalesce(tokens_output,0) o,
     coalesce(tokens_cache_read,0) r,coalesce(tokens_cache_creation,0) c,
     coalesce(tokens_reasoning,0) t
   FROM temp.expired_usage WHERE billing_team_id IS NOT NULL AND team_rollup_processed_at IS NULL
 )
 GROUP BY 1,2,4,5,6,7,8
)
GROUP BY 1,2,4,5,6,7
ON CONFLICT(team_id,api_key_id,provider,model,service_tier,date) DO UPDATE SET
 api_key_name=coalesce(excluded.api_key_name,api_key_name),
 total_requests=total_requests+excluded.total_requests,
 successful_requests=successful_requests+excluded.successful_requests,
 total_input_tokens=total_input_tokens+excluded.total_input_tokens,
 total_output_tokens=total_output_tokens+excluded.total_output_tokens,
 total_cache_read_tokens=total_cache_read_tokens+excluded.total_cache_read_tokens,
 total_cache_creation_tokens=total_cache_creation_tokens+excluded.total_cache_creation_tokens,
 total_reasoning_tokens=total_reasoning_tokens+excluded.total_reasoning_tokens,
 successful_input_tokens=successful_input_tokens+excluded.successful_input_tokens,
 successful_output_tokens=successful_output_tokens+excluded.successful_output_tokens,
 successful_cache_read_tokens=successful_cache_read_tokens+excluded.successful_cache_read_tokens,
 successful_cache_creation_tokens=successful_cache_creation_tokens+excluded.successful_cache_creation_tokens,
 successful_reasoning_tokens=successful_reasoning_tokens+excluded.successful_reasoning_tokens,
 token_shapes_json=(
   SELECT json_group_object(key,n) FROM (
     SELECT key,sum(value) n FROM (
       SELECT key,value FROM json_each(token_shapes_json)
       UNION ALL SELECT key,value FROM json_each(excluded.token_shapes_json)
     ) GROUP BY key
   )
 ),
 successful_token_shapes_json=(
   SELECT json_group_object(key,n) FROM (
     SELECT key,sum(value) n FROM (
       SELECT key,value FROM json_each(successful_token_shapes_json)
       UNION ALL SELECT key,value FROM json_each(excluded.successful_token_shapes_json)
     ) GROUP BY key
   )
 );
