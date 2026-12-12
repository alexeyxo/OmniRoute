CREATE TABLE IF NOT EXISTS daily_check_in_enabled_providers (
  provider TEXT PRIMARY KEY NOT NULL
);

CREATE TABLE IF NOT EXISTS daily_check_in_attempts (
  connection_id TEXT PRIMARY KEY NOT NULL REFERENCES provider_connections(id) ON DELETE CASCADE,
  provider TEXT NOT NULL,
  claim_day TEXT NOT NULL,
  outcome TEXT NOT NULL
);
