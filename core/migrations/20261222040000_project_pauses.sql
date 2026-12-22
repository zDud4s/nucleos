-- A project the owner paused: no new run, tick or scheduled work starts for it until the row is
-- removed. Its own table and not a `scoped_kill_switches` row: that one is the emergency stop many
-- gates read, and unpausing must never clear a safety kill. A present row means paused.
CREATE TABLE project_pauses (
    project_id TEXT PRIMARY KEY,
    paused_at  TEXT NOT NULL,
    reason     TEXT
);
