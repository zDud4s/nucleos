-- Central and nodes, phase 2: how far this node has pulled each project's context log.
--
-- `after_seq` is the highest `context_log.central_seq` of the project (by uid) whose item the node
-- has applied; the next pull asks for everything after it. It moves in the same transaction as the
-- applies, so a crash replays at most one page, and every apply is idempotent.
CREATE TABLE context_cursor (
    project_uid TEXT PRIMARY KEY,
    after_seq   INTEGER NOT NULL,
    pulled_at   TEXT
);
