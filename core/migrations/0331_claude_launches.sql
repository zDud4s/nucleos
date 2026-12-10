-- Durable ledger of claude execs (`limit_brake::admit`/`finish`): one row per launch, whether or not a
-- `runs` row exists. `at` is fixed-width RFC 3339 UTC seconds (the module's `stamp`), compared via
-- `datetime()`. `outcome` is NULL while running, then 'ok' | 'error'.
CREATE TABLE IF NOT EXISTS claude_launches (
    id INTEGER PRIMARY KEY,
    at TEXT NOT NULL,
    engine TEXT NOT NULL,
    user_turn INTEGER NOT NULL,
    outcome TEXT NULL
);
CREATE INDEX IF NOT EXISTS idx_claude_launches_at ON claude_launches (at);
