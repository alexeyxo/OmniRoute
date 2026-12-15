
CREATE TABLE IF NOT EXISTS radar_feed_cache (
  id         INTEGER PRIMARY KEY CHECK (id = 1),
  version    TEXT,
  tier       TEXT,
  payload    TEXT,
  signature  TEXT,
  fetched_at TEXT
);

CREATE TABLE IF NOT EXISTS radar_settings (
  id                      INTEGER PRIMARY KEY CHECK (id = 1),
  opt_in                  INTEGER NOT NULL DEFAULT 0,
  supporter_key_encrypted TEXT,
  updated_at              TEXT
);

INSERT OR IGNORE INTO radar_settings (id, opt_in, supporter_key_encrypted, updated_at)
VALUES (1, 0, NULL, datetime('now'));

CREATE TABLE IF NOT EXISTS radar_referrals_cache (
  id           INTEGER PRIMARY KEY CHECK (id = 1),
  generated_at TEXT,
  tier         TEXT,
  payload      TEXT,
  signature    TEXT,
  fetched_at   TEXT
);

CREATE TABLE IF NOT EXISTS radar_offers_cache (
  id         INTEGER PRIMARY KEY CHECK (id = 1),
  version    TEXT NOT NULL,
  tier       TEXT NOT NULL CHECK (tier = 'live'),
  payload    TEXT NOT NULL,
  signature  TEXT NOT NULL,
  fetched_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS radar_intel_cache (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  version TEXT NOT NULL,
  tier TEXT NOT NULL CHECK (tier = 'live'),
  payload TEXT NOT NULL,
  signature TEXT NOT NULL,
  supporter_identity TEXT NOT NULL,
  fetched_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS radar_local_model_state (
  provider     TEXT NOT NULL,
  model_id     TEXT NOT NULL,
  display_name TEXT,
  enabled      INTEGER CHECK (enabled IS NULL OR enabled IN (0, 1)),
  tombstoned   INTEGER NOT NULL DEFAULT 0 CHECK (tombstoned IN (0, 1)),
  updated_at   TEXT NOT NULL DEFAULT (datetime('now')),
  PRIMARY KEY (provider, model_id)
);
ALTER TABLE radar_feed_cache ADD COLUMN generated_at TEXT DEFAULT NULL;

CREATE TABLE IF NOT EXISTS radar_promotions_cache (
  id         INTEGER PRIMARY KEY CHECK (id = 1),
  version    TEXT NOT NULL,
  payload    TEXT NOT NULL,
  signature  TEXT NOT NULL,
  fetched_at TEXT NOT NULL
);

ALTER TABLE radar_settings ADD COLUMN star_pass_encrypted TEXT;
ALTER TABLE radar_settings ADD COLUMN star_github_token_encrypted TEXT;
ALTER TABLE radar_settings ADD COLUMN star_login TEXT;
ALTER TABLE radar_settings ADD COLUMN star_pass_expires_at TEXT;
ALTER TABLE radar_settings ADD COLUMN star_gate_mode TEXT;
ALTER TABLE radar_settings ADD COLUMN star_gate_enforce_after TEXT;
ALTER TABLE radar_settings ADD COLUMN star_last_gate_result TEXT;
