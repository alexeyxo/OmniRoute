-- One row per UTC bucket and set of reporting dimensions. A JSON key
-- distinguishes NULL from empty names, including on SQLite versions where
-- unique constraints allow multiple NULL values.
CREATE TABLE IF NOT EXISTS native_usage_rollup (
  timestamp TEXT NOT NULL, dimensions TEXT NOT NULL,
  provider TEXT, model TEXT, connection_id TEXT, api_key_id TEXT, api_key_name TEXT,
  service_tier TEXT, success INTEGER, error_code TEXT,
  requests INTEGER NOT NULL, tokens_input INTEGER, tokens_output INTEGER,
  tokens_cache_read INTEGER, tokens_cache_creation INTEGER, tokens_reasoning INTEGER,
  cache_missing INTEGER NOT NULL, cost REAL, charged REAL, list_price REAL,
  latency_ms INTEGER, first_request TEXT, last_request TEXT,
  PRIMARY KEY(timestamp, dimensions)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS native_turn_correlation ON conversation_turn_nodes(last_correlation_id)
  WHERE last_correlation_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS native_call_artifact ON call_logs(artifact_relpath)
  WHERE artifact_relpath IS NOT NULL;
