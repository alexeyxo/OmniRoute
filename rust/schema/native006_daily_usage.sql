-- Retain the UTC date of summaries imported from the TypeScript database.
CREATE TABLE IF NOT EXISTS daily_usage_summary (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  provider TEXT NOT NULL, model TEXT NOT NULL, date TEXT NOT NULL,
  total_requests INTEGER NOT NULL DEFAULT 0,
  total_input_tokens INTEGER NOT NULL DEFAULT 0,
  total_output_tokens INTEGER NOT NULL DEFAULT 0,
  total_cost REAL NOT NULL DEFAULT 0.0,
  created_at TEXT NOT NULL DEFAULT (datetime('now')),
  total_cache_read_tokens INTEGER, estimated_requests INTEGER,
  unknown_evidence_requests INTEGER, cached_input_unknown_requests INTEGER
);
CREATE INDEX IF NOT EXISTS idx_daily_usage_date ON daily_usage_summary(date);
