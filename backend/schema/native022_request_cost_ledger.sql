CREATE TABLE IF NOT EXISTS request_cost_ledger (
  id                INTEGER PRIMARY KEY AUTOINCREMENT,
  api_key_id        TEXT NOT NULL,
  provider          TEXT NOT NULL,
  model             TEXT NOT NULL,
  tokens_input      INTEGER NOT NULL DEFAULT 0,
  tokens_output     INTEGER NOT NULL DEFAULT 0,
  tokens_cache_read INTEGER NOT NULL DEFAULT 0,
  tokens_cache_creation INTEGER NOT NULL DEFAULT 0,
  tokens_reasoning  INTEGER NOT NULL DEFAULT 0,
  unit_price_input  REAL NOT NULL DEFAULT 0,
  unit_price_output REAL NOT NULL DEFAULT 0,
  amount_usd        REAL NOT NULL DEFAULT 0,
  service_tier      TEXT NOT NULL DEFAULT 'standard',
  success           INTEGER NOT NULL DEFAULT 1,
  timestamp         TEXT NOT NULL,
  request_id        TEXT,
  usage_evidence    TEXT
);

CREATE INDEX IF NOT EXISTS idx_rcl_api_key_timestamp ON request_cost_ledger(api_key_id, timestamp);
CREATE INDEX IF NOT EXISTS idx_rcl_timestamp ON request_cost_ledger(timestamp);

CREATE INDEX IF NOT EXISTS idx_rcl_request_id ON request_cost_ledger(request_id);
