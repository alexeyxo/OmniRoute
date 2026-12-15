-- 038: Compression analytics table for Phase 5 feature
CREATE TABLE IF NOT EXISTS compression_analytics (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  timestamp TEXT NOT NULL,
  combo_id TEXT,
  provider TEXT,
  mode TEXT NOT NULL,
  original_tokens INTEGER NOT NULL,
  compressed_tokens INTEGER NOT NULL,
  tokens_saved INTEGER NOT NULL,
  duration_ms INTEGER,
  request_id TEXT
);
CREATE TABLE IF NOT EXISTS compression_engine_breakdown (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  timestamp TEXT NOT NULL,
  request_id TEXT,
  engine TEXT NOT NULL,
  original_tokens INTEGER NOT NULL DEFAULT 0,
  compressed_tokens INTEGER NOT NULL DEFAULT 0,
  tokens_saved INTEGER NOT NULL DEFAULT 0,
  duration_ms INTEGER
);
CREATE INDEX IF NOT EXISTS idx_ceb_engine_ts ON compression_engine_breakdown(engine, timestamp);
CREATE INDEX IF NOT EXISTS idx_ceb_request ON compression_engine_breakdown(request_id);
CREATE INDEX IF NOT EXISTS native_compression_time ON compression_analytics(timestamp);
