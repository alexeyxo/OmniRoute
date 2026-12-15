WITH log_targets AS (
    SELECT provider, coalesce(connection_id, '') AS account_id,
           coalesce(model, requested_model, 'unknown') AS model,
           status, duration, timestamp, id,
           CASE WHEN status < 200 OR status >= 400 OR error IS NOT NULL
                THEN 1 ELSE 0 END AS is_error
    FROM call_logs
    WHERE request_type IS NOT 'upstream_http_attempt'
      AND provider IS NOT NULL AND provider <> '-' AND timestamp >= ?
), ranked AS (
    SELECT *,
        row_number() OVER (PARTITION BY provider,account_id,model ORDER BY timestamp DESC,id DESC) AS latest,
        row_number() OVER (PARTITION BY provider,account_id,model,is_error ORDER BY timestamp DESC,id DESC) AS latest_error
    FROM log_targets
)
SELECT provider, account_id, model, count(*) AS requests,
       count(*) FILTER (WHERE status >= 200 AND status < 400) AS successes,
       cast(round(avg(duration)) AS INTEGER) AS avg_latency_ms,
       max(timestamp) AS last_request_at,
       max(timestamp) FILTER (WHERE is_error) AS last_error_at,
       max(status) FILTER (WHERE latest = 1) AS last_status,
       max(status) FILTER (WHERE is_error AND latest_error = 1) AS last_error_status
FROM ranked GROUP BY provider,account_id,model
