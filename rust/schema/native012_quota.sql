CREATE TABLE IF NOT EXISTS quota_consumption (
  api_key_id TEXT NOT NULL,
  dimension_key TEXT NOT NULL,
  bucket_index INTEGER NOT NULL,
  consumed REAL NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (api_key_id, dimension_key, bucket_index)
);

CREATE INDEX IF NOT EXISTS idx_quota_consumption_dim_bucket
  ON quota_consumption(dimension_key, bucket_index);

CREATE INDEX IF NOT EXISTS idx_quota_consumption_updated_at
  ON quota_consumption(updated_at);

CREATE TABLE IF NOT EXISTS provider_plans (
  connection_id TEXT PRIMARY KEY,
  provider TEXT NOT NULL,
  dimensions_json TEXT NOT NULL,
  source TEXT NOT NULL CHECK (source IN ('auto','manual')) DEFAULT 'manual',
  updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_provider_plans_provider
  ON provider_plans(provider);

CREATE TABLE IF NOT EXISTS quota_pools (
  id TEXT PRIMARY KEY,
  connection_id TEXT NOT NULL,
  group_id TEXT,
  borrow_mode TEXT NOT NULL DEFAULT 'saturation',
  member_breakdown INTEGER NOT NULL DEFAULT 0,
  name TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_quota_pools_connection
  ON quota_pools(connection_id);

CREATE TABLE IF NOT EXISTS quota_allocations (
  pool_id TEXT NOT NULL REFERENCES quota_pools(id) ON DELETE CASCADE,
  api_key_id TEXT NOT NULL,
  weight REAL NOT NULL CHECK (weight >= 0 AND weight <= 100),
  lending_percent INTEGER NOT NULL DEFAULT 0,
  lending_until INTEGER,
  cap_value REAL,
  cap_unit TEXT CHECK (cap_unit IN ('percent','requests','tokens','usd')),
  policy TEXT NOT NULL CHECK (policy IN ('hard','soft','burst')) DEFAULT 'hard',
  PRIMARY KEY (pool_id, api_key_id)
);

CREATE INDEX IF NOT EXISTS idx_quota_allocations_apikey
  ON quota_allocations(api_key_id);

CREATE TABLE IF NOT EXISTS quota_pool_connections (
  pool_id       TEXT NOT NULL,
  connection_id TEXT NOT NULL,
  created_at    TEXT NOT NULL DEFAULT (datetime('now')),
  PRIMARY KEY (pool_id, connection_id)
);

CREATE INDEX IF NOT EXISTS idx_quota_pool_connections_pool
  ON quota_pool_connections(pool_id);

INSERT OR IGNORE INTO quota_pool_connections (pool_id, connection_id)
  SELECT id, connection_id FROM quota_pools
  WHERE connection_id IS NOT NULL AND connection_id <> '';

CREATE TABLE IF NOT EXISTS quota_groups (
  id         TEXT PRIMARY KEY,
  name       TEXT NOT NULL,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

INSERT OR IGNORE INTO quota_groups (id, name) VALUES ('group-demo', 'GroupDemo');

CREATE TABLE IF NOT EXISTS quota_allocation_model_caps (
  pool_id    TEXT NOT NULL,
  api_key_id TEXT NOT NULL,
  model      TEXT NOT NULL,
  cap_value  REAL NOT NULL CHECK (cap_value > 0),
  cap_unit   TEXT NOT NULL CHECK (cap_unit IN ('percent','requests','tokens','usd')),
  PRIMARY KEY (pool_id, api_key_id, model)
);

CREATE INDEX IF NOT EXISTS idx_qamc_pool_key
  ON quota_allocation_model_caps(pool_id, api_key_id);

CREATE TABLE IF NOT EXISTS quota_schedules (
  id             TEXT    PRIMARY KEY,
  pool_id        TEXT    NOT NULL,
  label          TEXT,
  days           TEXT    NOT NULL,
  start_minute   INTEGER NOT NULL CHECK (start_minute >= 0 AND start_minute < 1440),
  end_minute     INTEGER NOT NULL CHECK (end_minute > 0 AND end_minute <= 1440),
  timezone       TEXT,
  mode           TEXT    NOT NULL DEFAULT 'allow' CHECK (mode IN ('allow','block')),
  reserves       TEXT,
  budget_value   REAL             CHECK (budget_value IS NULL OR budget_value > 0),
  budget_unit    TEXT             CHECK (budget_unit IS NULL OR budget_unit IN ('requests','tokens','usd')),
  budget_window  TEXT    NOT NULL DEFAULT 'daily' CHECK (budget_window IN ('hourly','5h','daily','weekly','monthly')),
  priority       INTEGER NOT NULL DEFAULT 0,
  enabled        INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
  created_at     TEXT    NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_quota_schedules_pool
  ON quota_schedules(pool_id, enabled);

CREATE TABLE IF NOT EXISTS quota_percent_ledger (
  pool_id TEXT NOT NULL,
  connection_id TEXT NOT NULL,
  quota_window TEXT NOT NULL,
  rev INTEGER NOT NULL,
  last_used REAL NOT NULL,
  baseline REAL NOT NULL,
  reset_at INTEGER,
  read_at INTEGER NOT NULL,
  keys_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (pool_id, connection_id, quota_window)
);

CREATE TABLE IF NOT EXISTS quota_percent_ledger_tokens (
  pool_id TEXT NOT NULL,
  connection_id TEXT NOT NULL,
  api_key_id TEXT NOT NULL,
  tokens REAL NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (pool_id, connection_id, api_key_id)
);

CREATE INDEX IF NOT EXISTS idx_quota_percent_ledger_updated_at
  ON quota_percent_ledger(updated_at);

CREATE INDEX IF NOT EXISTS idx_quota_percent_ledger_tokens_updated_at
  ON quota_percent_ledger_tokens(updated_at);

CREATE TABLE IF NOT EXISTS native_quota_audit (
  id INTEGER PRIMARY KEY,
  created TEXT NOT NULL,
  action TEXT NOT NULL,
  target TEXT NOT NULL,
  metadata TEXT NOT NULL,
  request_id TEXT
);
