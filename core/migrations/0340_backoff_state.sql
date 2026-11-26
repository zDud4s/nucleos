-- Durable backoff state (`backoff_store`): one row per (kind, key) that is backing off after
-- failures, so a daemon restart does not forget the streak. `attempts` is the consecutive failures;
-- `next_allowed_at` is an RFC 3339 UTC wall-clock instant (never a monotonic Instant, which dies with
-- the process). Kinds: "spec_backlog", "resolver", "fix".
CREATE TABLE IF NOT EXISTS backoff_state (
    kind TEXT NOT NULL,
    key TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_allowed_at TEXT NOT NULL,
    PRIMARY KEY (kind, key)
);
