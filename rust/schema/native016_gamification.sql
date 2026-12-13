-- Migration 060: Gamification leaderboard, badges, XP, token ledger, invites, community servers

CREATE TABLE IF NOT EXISTS leaderboard (
  api_key_id TEXT NOT NULL,
  scope TEXT NOT NULL DEFAULT 'global',
  score INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT NOT NULL DEFAULT (datetime('now')),
  PRIMARY KEY (api_key_id, scope)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_leaderboard_scope_score
  ON leaderboard (scope, score DESC, api_key_id);

CREATE TABLE IF NOT EXISTS user_levels (
  api_key_id TEXT PRIMARY KEY,
  total_xp INTEGER NOT NULL DEFAULT 0,
  current_level INTEGER NOT NULL DEFAULT 1,
  updated_at TEXT NOT NULL DEFAULT (datetime('now'))
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS badge_definitions (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  description TEXT,
  icon TEXT,
  category TEXT,
  rarity TEXT NOT NULL DEFAULT 'common',
  criteria TEXT,
  hidden INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS user_badges (
  api_key_id TEXT NOT NULL,
  badge_id TEXT NOT NULL,
  unlocked_at TEXT NOT NULL DEFAULT (datetime('now')),
  PRIMARY KEY (api_key_id, badge_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_user_badges_badge_id
  ON user_badges (badge_id);

CREATE TABLE IF NOT EXISTS xp_audit_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  api_key_id TEXT NOT NULL,
  action TEXT NOT NULL,
  xp_earned INTEGER NOT NULL,
  metadata TEXT,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_xp_audit_log_api_key_created
  ON xp_audit_log (api_key_id, created_at);

CREATE TABLE IF NOT EXISTS token_ledger (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  from_api_key_id TEXT NOT NULL,
  to_api_key_id TEXT NOT NULL,
  amount INTEGER NOT NULL CHECK (amount > 0),
  reason TEXT,
  idempotency_key TEXT UNIQUE,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS invite_tokens (
  id TEXT PRIMARY KEY,
  code TEXT NOT NULL UNIQUE,
  token_hash TEXT NOT NULL UNIQUE,
  created_by TEXT NOT NULL,
  used_by TEXT,
  server_url TEXT,
  max_uses INTEGER NOT NULL DEFAULT 1,
  use_count INTEGER NOT NULL DEFAULT 0,
  expires_at TEXT,
  revoked_at TEXT,
  created_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE INDEX IF NOT EXISTS idx_invite_tokens_code
  ON invite_tokens (code);

CREATE INDEX IF NOT EXISTS idx_invite_tokens_token_hash
  ON invite_tokens (token_hash);

CREATE TABLE IF NOT EXISTS community_servers (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  url TEXT NOT NULL,
  api_key_hash TEXT NOT NULL,
  connected_at TEXT NOT NULL DEFAULT (datetime('now')),
  last_sync_at TEXT,
  status TEXT NOT NULL DEFAULT 'connected' CHECK (status IN ('connected', 'disconnected', 'error')),
  error_message TEXT
);
-- Migration 176: Durable per-key/per-action counters for gamification (#12546)
--
-- getActionCount() (src/lib/gamification/badges.ts) and checkActionCountBadges()
-- (src/lib/gamification/events.ts) used to count rows directly in xp_audit_log,
-- which cleanupXpAuditLog() prunes by retention.xpAuditLog (default 30 days). So
-- the "lifetime" action-count milestones (First Token, Token Consumer, …) were
-- really "requests in the last 30 days" and were lost once the audit rows aged
-- out. This table keeps a durable running total per (api_key_id, action) that the
-- retention prune never touches — mirroring how user_levels.total_xp is a durable
-- aggregate rather than a live COUNT over xp_audit_log.

CREATE TABLE IF NOT EXISTS xp_action_counts (
  api_key_id TEXT NOT NULL,
  action TEXT NOT NULL,
  count INTEGER NOT NULL DEFAULT 0,
  updated_at TEXT NOT NULL DEFAULT (datetime('now')),
  PRIMARY KEY (api_key_id, action)
) WITHOUT ROWID;

-- Backfill current lifetime totals from whatever xp_audit_log rows survive today.
-- Uses the same per-row weight getActionCount() applied: the metadata `amount`
-- when present (token_share records the shared amount there), otherwise 1.
-- INSERT OR IGNORE keeps the migration idempotent if it is ever re-executed.
INSERT OR IGNORE INTO xp_action_counts (api_key_id, action, count, updated_at)
SELECT
  api_key_id,
  action,
  SUM(COALESCE(CAST(json_extract(metadata, '$.amount') AS INTEGER), 1)) AS count,
  datetime('now')
FROM xp_audit_log
GROUP BY api_key_id, action;
-- Migration: xp_audit_log_created_at_index
-- Version:   20261115153452 (UTC YYYYMMDDHHMMSS; creation order, not merge order)
-- Created by `npm run db:new-migration`. Guide: docs/ops/DATABASE_GUIDE.md
--
-- Rules:
--   * Idempotent DDL: CREATE TABLE IF NOT EXISTS, CREATE INDEX IF NOT EXISTS,
--     DROP ... IF EXISTS, INSERT OR IGNORE. The runner wraps the file in a transaction.
--   * Do not depend on a migration with a NEWER timestamp: files apply in timestamp
--     order (old 001-241 first, then date-named ones, then ee- ones), so a
--     dependency on a newer file breaks fresh databases.
--   * Regenerate the name only while the migration is not merged. Once merged,
--     never rename or delete it (databases that applied it would run it again):
--     create a new migration instead.
--   * Before opening the PR run: npm run test:migrations:fresh
--     and npm run check:migration-numbering
-- validateScoreChange() groups the last hour of xp_audit_log by key to get the global mean
-- and variance. The only existing index starts with api_key_id, so without sqlite_stat1
-- SQLite scans every retained audit row. This index starts with created_at and carries
-- api_key_id and xp_earned, so the hourly range is a covering index search that never
-- reads the table. Additive only: no change for callers.

CREATE INDEX IF NOT EXISTS idx_xp_audit_log_created_cover
  ON xp_audit_log(created_at, api_key_id, xp_earned);
