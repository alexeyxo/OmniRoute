-- Round per provider before weighting by the number of latency samples.
WITH raw AS (
    SELECT c.provider, count(*) AS requests,
           count(*) FILTER (WHERE c.status >= 200 AND c.status < 400) AS successes,
           round(avg(c.duration)) AS latency, count(c.duration) AS samples,
           max(c.timestamp) AS last_seen
    FROM call_logs c
    WHERE c.request_type IS NOT 'upstream_http_attempt' AND c.provider != '-'
      AND c.timestamp >= ?1
      AND (EXISTS (SELECT 1 FROM provider_connections pc WHERE pc.provider = c.provider)
           OR c.provider IN (SELECT value FROM json_each(?2)))
    GROUP BY c.provider
)
SELECT coalesce(f.value, r.provider) AS provider,
       sum(requests) AS requests, sum(successes) AS successes,
       round(sum(latency * samples) / nullif(sum(samples), 0)) AS avg_latency_ms,
       max(last_seen) AS last_request_at
FROM raw r LEFT JOIN json_each(?3) f ON f.key = r.provider
GROUP BY coalesce(f.value, r.provider)
