CREATE TABLE IF NOT EXISTS api_key_quota_limits (
  api_key_id         TEXT PRIMARY KEY,
  tpm_limit          INTEGER,
  rpm_limit          INTEGER,
  monthly_amount_usd REAL,
  updated_at         TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS api_key_quota_counters (
  api_key_id    TEXT NOT NULL,
  dimension_key TEXT NOT NULL,
  bucket_index  INTEGER NOT NULL,
  consumed      REAL NOT NULL DEFAULT 0,
  updated_at    INTEGER NOT NULL,
  PRIMARY KEY (api_key_id, dimension_key, bucket_index)
);

CREATE INDEX IF NOT EXISTS idx_akqc_dim_bucket ON api_key_quota_counters(dimension_key, bucket_index);
CREATE INDEX IF NOT EXISTS idx_akqc_updated_at ON api_key_quota_counters(updated_at);

-- Private calls have no request ledger entry. Retain only an aggregate for
-- enforcing a configured monthly cap, without a provider, model or run id.
CREATE TABLE IF NOT EXISTS native_private_monthly_spend (
  api_key_id TEXT PRIMARY KEY,
  month TEXT NOT NULL,
  amount_usd REAL NOT NULL
);
