-- Durable count of the boots that relaunched a node (`tree_job::boot_counter`). `count` is what the
-- node has spent since its last real progress or owner answer; `peak_seen` and `answer_seq` are the
-- progress / owner-answer marks that count was measured against, `last_key` the launch key of the
-- latest counted relaunch (a replay of it is not counted twice) and `decision_id` the one owner
-- decision raised once the cap was hit.
CREATE TABLE IF NOT EXISTS boot_relaunches (
    node_id TEXT PRIMARY KEY,
    count INTEGER NOT NULL DEFAULT 0,
    peak_seen INTEGER NOT NULL DEFAULT 0,
    answer_seq INTEGER NOT NULL DEFAULT 0,
    last_key TEXT NULL,
    decision_id TEXT NULL,
    updated_at TEXT NOT NULL
);
