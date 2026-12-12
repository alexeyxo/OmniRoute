CREATE TABLE compression_combos(
 id TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT DEFAULT '',
 pipeline TEXT NOT NULL, language_packs TEXT NOT NULL, output_mode INTEGER DEFAULT 0,
 output_mode_intensity TEXT DEFAULT 'full', output_styles TEXT DEFAULT '[]',
 is_default INTEGER DEFAULT 0, created_at TEXT DEFAULT(datetime('now')), updated_at TEXT DEFAULT(datetime('now'))
);
CREATE UNIQUE INDEX compression_one_default ON compression_combos(is_default) WHERE is_default=1;
CREATE TABLE compression_combo_assignments(
 id TEXT PRIMARY KEY, compression_combo_id TEXT NOT NULL REFERENCES compression_combos(id) ON DELETE CASCADE,
 routing_combo_id TEXT NOT NULL UNIQUE, created_at TEXT NOT NULL
);
CREATE INDEX compression_by_combo ON compression_combo_assignments(compression_combo_id);
INSERT INTO compression_combos(id,name,description,pipeline,language_packs,is_default)
VALUES('default-caveman','Standard Savings','Default lossless dedup and whitespace compression',
 '[{"engine":"session-dedup"},{"engine":"lite"}]','["en"]',1);
CREATE TABLE IF NOT EXISTS compression_run_telemetry (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  timestamp INTEGER NOT NULL,
  request_id TEXT,
  model TEXT,
  provider TEXT,
  source TEXT,
  tokens_before INTEGER NOT NULL,
  tokens_after INTEGER NOT NULL,
  ratio REAL,
  cost_delta REAL,
  output_styles TEXT,
  output_style_bypass TEXT,
  output_tokens INTEGER
);
