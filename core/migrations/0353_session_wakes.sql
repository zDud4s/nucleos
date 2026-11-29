-- Wake-ups owed to the session that launched a tree (`tree_job::session_wake`): the tree landed,
-- was held or abandoned, or needs an owner decision. One row per (tree, event key), so a scan that
-- sees the same fact twice enqueues once. `state` is a closed vocabulary validated in Rust:
-- pending, delivered, failed, refused (a cap was reached), skipped (no launching session known).
-- `event_key` is the event, plus the decision id for a `decision` event.
-- `project_id` is '' when the tree has none. A daemon restart re-arms the `pending` rows.
CREATE TABLE session_wakes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    tree_id TEXT NOT NULL,
    event TEXT NOT NULL,
    event_key TEXT NOT NULL,
    session_id TEXT NOT NULL,
    project_id TEXT NOT NULL DEFAULT '',
    message TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending',
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    -- Not-before of the next delivery attempt (RFC 3339); '' means "now". Set by the backoff.
    next_at TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (tree_id, event_key)
);

CREATE INDEX session_wakes_state ON session_wakes (state, created_at);
CREATE INDEX session_wakes_project ON session_wakes (project_id, created_at);
