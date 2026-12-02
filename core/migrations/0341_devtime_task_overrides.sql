-- Task boundaries the owner corrected (spec 2026-10-04-devtime-design §4). A re-inference never
-- touches this table: it is read after the inference and wins over every soft signal.
--
-- `kind` is a Rust constant (`join`, `split`, `rename`), not a CHECK, like the rest of devtime.
--   split  : a task starts at (session_id, turn_seq).
--   join   : the soft boundary before (session_id, turn_seq) is removed (a hard marker still wins).
--   rename : the task that starts at (session_id, turn_seq) is called `name`.
-- Only the turn's position and a short owner-written label are stored; never message text.

CREATE TABLE devtime_task_overrides (
    session_id TEXT NOT NULL,
    turn_seq INTEGER NOT NULL,
    kind TEXT NOT NULL,
    name TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (session_id, turn_seq, kind)
);
