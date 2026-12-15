CREATE TABLE IF NOT EXISTS model_context_overrides (
  provider TEXT NOT NULL,
  model_id TEXT NOT NULL,
  real_context INTEGER NOT NULL,
  source TEXT NOT NULL DEFAULT 'manual',
  refreshed_at TEXT NOT NULL DEFAULT (datetime('now')),
  PRIMARY KEY (provider, model_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_mco_source ON model_context_overrides (source);

CREATE TABLE IF NOT EXISTS model_capability_overrides (
  provider TEXT NOT NULL,
  model_id TEXT NOT NULL,
  override_key TEXT NOT NULL,
  override_value TEXT NOT NULL,
  refreshed_at TEXT NOT NULL DEFAULT (datetime('now')),
  PRIMARY KEY (provider, model_id, override_key)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_model_capability_overrides_key
  ON model_capability_overrides (override_key);
