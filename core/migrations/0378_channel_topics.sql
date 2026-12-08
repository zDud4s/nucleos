-- The forum topics the daemon created, one per channel and category.
--
-- Derived state, kept apart from `channels/<id>`: that document is the owner's and is never
-- rewritten by the daemon. A `topics` entry there wins over the row here.
--
-- `conversation_ref` is NULL until the topic exists (`creating`, `unavailable`). `notified_at`
-- records that the owner was told about `reason`, so one cause gives one notice.
CREATE TABLE channel_topics (
    channel          TEXT NOT NULL,
    category         TEXT NOT NULL,
    conversation_ref TEXT,
    name             TEXT NOT NULL,
    state            TEXT NOT NULL CHECK (state IN ('creating', 'active', 'stale', 'unavailable')),
    reason           TEXT CHECK (reason IN ('not_forum', 'no_rights', 'deleted')),
    notified_at      TEXT,
    created_at       TEXT NOT NULL,
    PRIMARY KEY (channel, category)
);
