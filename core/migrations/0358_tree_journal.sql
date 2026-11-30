-- Tree journal: an append-only, timestamped log per tree and branch, the owner's plain-language
-- summary on nodes and jobs, the single global last-visit row and the stored briefing snapshots.
--
-- `tree_journal` rows are only ever inserted. `seq` is assigned per tree_job_id (1, 2, ...) by the
-- writer, so a tree's rows read in order. `node_id` is NULL for daemon facts that belong to the
-- branch, not to a node. `kind` is a closed vocabulary validated in Rust, not here. `payload` is
-- JSON text or NULL. `at` is RFC 3339 text, the house convention.
--
-- Retention: nothing prunes `tree_jobs` (only tests delete from it), so the journal lives as long as
-- the job row does, and `ON DELETE CASCADE` keeps it consistent if a pruner ever appears. SQLite
-- enforces the cascade only with `PRAGMA foreign_keys = ON`, which the pool turns on.
CREATE TABLE tree_journal (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    tree_job_id TEXT NOT NULL REFERENCES tree_jobs (id) ON DELETE CASCADE,
    branch TEXT NOT NULL,
    node_id TEXT,
    seq INTEGER NOT NULL,
    at TEXT NOT NULL,
    kind TEXT NOT NULL,
    author TEXT NOT NULL,
    text TEXT NOT NULL,
    payload TEXT,
    UNIQUE (tree_job_id, seq)
);

CREATE INDEX tree_journal_branch ON tree_journal (tree_job_id, branch, seq);
CREATE INDEX tree_journal_node_kind ON tree_journal (node_id, kind) WHERE node_id IS NOT NULL;
CREATE INDEX tree_journal_at ON tree_journal (at);

-- The owner's three plain-language sentences, written at node close (nullable: old rows have none).
ALTER TABLE work_nodes ADD COLUMN purpose TEXT;
ALTER TABLE work_nodes ADD COLUMN what_it_did TEXT;
ALTER TABLE work_nodes ADD COLUMN what_changes_for_you TEXT;

-- The human title and purpose of a tree, written by the conductor at launch (nullable: old rows
-- keep NULL and show their id plus a shortened goal).
ALTER TABLE tree_jobs ADD COLUMN title TEXT;
ALTER TABLE tree_jobs ADD COLUMN purpose TEXT;

-- The one global "last visit" mark: a single row (id = 1), set when the owner dismisses a briefing
-- ("Seen"). The first Seen wins; see `tree_journal::mark_seen`.
CREATE TABLE journal_last_visit (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    visited_at TEXT NOT NULL
);

-- Every briefing shown is kept as a snapshot of its window, so it can be reopened as it was.
-- `body` is the briefing JSON.
CREATE TABLE briefing_snapshots (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    window_from TEXT NOT NULL,
    window_to TEXT NOT NULL,
    created_at TEXT NOT NULL,
    body TEXT NOT NULL
);

CREATE INDEX briefing_snapshots_to ON briefing_snapshots (window_to DESC);
