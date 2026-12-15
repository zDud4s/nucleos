-- Append-only log of decision events (decision.created / decision.answered) and the cursors of
-- whoever reads it (the detector's watermark and named subscribers). See core/src/decision_events.
CREATE TABLE decision_events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    event TEXT NOT NULL,
    decision_id TEXT NOT NULL,
    tree_id TEXT,
    branch TEXT,
    node_id TEXT,
    kind TEXT NOT NULL,
    owner_bound INTEGER NOT NULL,
    origin TEXT,
    question_head TEXT NOT NULL,
    reopened INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE INDEX decision_events_decision ON decision_events (decision_id, seq);
CREATE TABLE decision_event_cursors (
    name TEXT PRIMARY KEY,
    seq INTEGER NOT NULL,
    updated_at TEXT NOT NULL
);
