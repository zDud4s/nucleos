-- A single-spec finish request (`POST /backlog/finish` with a `spec_id`), kept until a pass has
-- served it: one that found the project's claim taken is run by the sweeper, also after a restart.
-- The run keeps single-spec semantics. A finish cancel of the spec deletes the row. No foreign
-- keys, ids as TEXT.
CREATE TABLE spec_finish_spec_intents (
    spec_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    created_at TEXT NOT NULL
);
