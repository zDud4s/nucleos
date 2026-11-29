-- Tree journal: an append-only, timestamped log per tree and per branch (spec "diario das arvores" 4.1).
--
-- `seq` counts per tree and is the order of record; `(tree_job_id, seq)` is the key. `branch` is NULL
-- for an entry about the whole tree, `node_id` is NULL for an entry written by the daemon on no node's
-- behalf. `kind` and `author` are closed vocabularies validated in Rust, not here, like
-- `tree_jobs.state`. `payload` is JSON text. `at` is RFC 3339 text, the house convention.
-- Retention: the journal lives as long as its job. Nothing prunes `tree_jobs` today; if something
-- ever does, the cascade takes the journal with it.
CREATE TABLE tree_journal (
    tree_job_id TEXT NOT NULL REFERENCES tree_jobs(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    branch TEXT,
    node_id TEXT,
    at TEXT NOT NULL,
    kind TEXT NOT NULL,
    author TEXT NOT NULL,
    text TEXT NOT NULL DEFAULT '',
    payload TEXT,
    PRIMARY KEY (tree_job_id, seq)
);
CREATE INDEX tree_journal_branch ON tree_journal (tree_job_id, branch, seq);
CREATE INDEX tree_journal_node ON tree_journal (tree_job_id, node_id);
CREATE INDEX tree_journal_at ON tree_journal (at);

-- Owner-facing title and purpose of a tree, written by the conductor at launch. Nullable: older
-- trees have neither (decision (d): they show the id and the shortened goal).
ALTER TABLE tree_jobs ADD COLUMN title TEXT;
ALTER TABLE tree_jobs ADD COLUMN para_que_serve TEXT;

-- The three plain-language fields a node gives when it closes (spec 4.3). Nullable: a node that
-- dies without closing has none.
ALTER TABLE work_nodes ADD COLUMN para_que_serve TEXT;
ALTER TABLE work_nodes ADD COLUMN o_que_fez TEXT;
ALTER TABLE work_nodes ADD COLUMN o_que_muda_para_ti TEXT;

-- The owner's last visit to the briefing: one global row, `id` pinned to 1 (spec 5(f)).
CREATE TABLE briefing_visit (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    visited_at TEXT NOT NULL
);

-- Every briefing shown, kept with its window `[from_at, to_at]` so it can be reopened as it was.
CREATE TABLE briefing_snapshots (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    from_at TEXT NOT NULL,
    to_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    payload TEXT NOT NULL
);
