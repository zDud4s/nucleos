-- Central and nodes, phase 2: the project's state-dir files (plans, specs, loops, notes, spikes,
-- handoffs) as append-only versions.
--
-- A version is never edited. `central_seq` NULL means local-pending: written here, not yet
-- replicated. `project_uid` is NULL on a node and set on the central. `fork` marks a version whose
-- parent was not the head when it reached the central.
CREATE TABLE context_files (
    version_id        TEXT PRIMARY KEY,
    project_id        TEXT NOT NULL,
    project_uid       TEXT,
    rel_path          TEXT NOT NULL,
    sha256            TEXT NOT NULL,
    content           TEXT NOT NULL,
    origin_machine_id TEXT NOT NULL,
    parent_version_id TEXT,
    central_seq       INTEGER,
    fork              INTEGER NOT NULL DEFAULT 0,
    created_at        TEXT NOT NULL
);

CREATE INDEX context_files_project_path
    ON context_files (project_id, rel_path, central_seq);
CREATE INDEX context_files_uid_path
    ON context_files (project_uid, rel_path, central_seq);

-- What the disk held when a file was last versioned or materialized: the scan's prefilter
-- (an equal mtime and size is not even read) and the base the materializer compares against.
CREATE TABLE context_file_state (
    project_id    TEXT NOT NULL,
    rel_path      TEXT NOT NULL,
    last_sha256   TEXT NOT NULL,
    last_mtime_ns INTEGER NOT NULL,
    last_size     INTEGER NOT NULL,
    PRIMARY KEY (project_id, rel_path)
);
