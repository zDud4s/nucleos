-- Chat asks (a tool call a conversation is waiting to be allowed) as rows, so they survive a restart
-- and `/waiting/count` can count them. The hook's live channel stays in memory; this row is only the
-- record: `pending` while standing, `answered` once somebody decided, `expired` when the wait ended
-- without an answer (hook cut, chat gone, ghost). DDL only.
CREATE TABLE IF NOT EXISTS chat_asks (
    id          TEXT PRIMARY KEY,
    chat_id     TEXT NOT NULL,
    run_id      INTEGER NOT NULL,
    tool        TEXT NOT NULL,
    detail      TEXT,
    status      TEXT NOT NULL DEFAULT 'pending'
                CHECK (status IN ('pending', 'answered', 'expired')),
    allowed     INTEGER,
    created_at  TEXT NOT NULL,
    resolved_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_chat_asks_pending ON chat_asks (status, chat_id);
