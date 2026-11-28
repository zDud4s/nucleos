-- Tree journal (spec 2026-11-28 diario das arvores, 4.1/4.3/4.5): an append-only, timestamped log
-- per tree and branch, the owner's plain-language summary on nodes and jobs, the single global
-- last-visit row and the stored briefing snapshots.
--
-- `tree_journal` rows are only ever inserted. `seq` is assigned per tree_job_id (1, 2, ...) by the
-- writer, so a tree's rows read in order. `node_id` is NULL for daemon facts that belong to the
-- branch, not to a node. `kind` is a closed vocabulary validated in Rust. The rows die with their
-- tree job (`ON DELETE CASCADE`), so the journal lives as long as the job row does. `at` is RFC 3339
-- text, the house convention.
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

-- Append-only: rows can never be updated. Deletion is left open on purpose: the only delete is the
-- `ON DELETE CASCADE` from the tree job (no pruning of tree_jobs exists outside tests today).
CREATE TRIGGER tree_journal_no_update BEFORE UPDATE ON tree_journal
BEGIN
    SELECT RAISE(ABORT, 'tree_journal is append-only');
END;

-- The owner's three plain-language sentences, written at node close (nullable: old rows have none).
ALTER TABLE work_nodes ADD COLUMN para_que_serve TEXT;
ALTER TABLE work_nodes ADD COLUMN o_que_fez TEXT;
ALTER TABLE work_nodes ADD COLUMN o_que_muda_para_ti TEXT;

-- The human title and purpose of a tree, written by the conductor at launch (nullable: old rows).
ALTER TABLE tree_jobs ADD COLUMN title TEXT;
ALTER TABLE tree_jobs ADD COLUMN para_que_serve TEXT;

-- The one global "last visit" mark: a single row (id = 1), set when the owner dismisses a briefing.
CREATE TABLE journal_last_visit (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    visited_at TEXT NOT NULL
);

-- Every briefing shown is kept as a snapshot of its window, so it can be reopened as it was.
CREATE TABLE journal_briefings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    window_from TEXT NOT NULL,
    window_to TEXT NOT NULL,
    json TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX journal_briefings_to ON journal_briefings (window_to DESC);
