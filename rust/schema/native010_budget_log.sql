CREATE TABLE IF NOT EXISTS domain_budget_reset_logs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    api_key_id TEXT NOT NULL,
    reset_interval TEXT NOT NULL,
    previous_spend REAL NOT NULL DEFAULT 0,
    reset_at INTEGER NOT NULL,
    next_reset_at INTEGER NOT NULL,
    period_start INTEGER NOT NULL,
    period_end INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_native_budget_resets ON domain_budget_reset_logs(api_key_id,reset_at);
CREATE INDEX IF NOT EXISTS idx_native_cost_period ON domain_cost_history(api_key_id,timestamp);
