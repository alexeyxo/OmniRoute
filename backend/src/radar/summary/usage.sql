SELECT coalesce((
    SELECT sum(tokens_input + tokens_output) FROM usage_history
    WHERE timestamp >= strftime('%Y-%m-01T00:00:00.000Z','now')
      AND timestamp < strftime('%Y-%m-01T00:00:00.000Z','now','+1 month')
), 0) + coalesce((
    SELECT sum(total_input_tokens + total_output_tokens) FROM daily_usage_summary
    WHERE date >= strftime('%Y-%m-01','now')
), 0)
