-- Central and nodes, phase 2: the project's memory and decisions as an append-only log of entries.
--
-- An entry is never edited: a correction is a new entry whose `supersedes` lists the ids it
-- replaces. `kind` is `memory` or `decision`, checked in Rust (as `knowledge` does), not here.
-- `project_uid` is NULL on a node and set on the central.
CREATE TABLE context_entries (
    entry_id          TEXT PRIMARY KEY,
    project_id        TEXT NOT NULL,
    kind              TEXT NOT NULL,
    origin_machine_id TEXT NOT NULL,
    topic             TEXT NOT NULL,
    body              TEXT NOT NULL,
    supersedes        TEXT NOT NULL DEFAULT '[]',
    created_at        TEXT NOT NULL,
    project_uid       TEXT
);

CREATE INDEX context_entries_project_kind_created
    ON context_entries (project_id, kind, created_at);
CREATE INDEX context_entries_uid_kind_created
    ON context_entries (project_uid, kind, created_at);

-- What was refused on the way in (a secret in a pulled or imported item). It records that and why,
-- never the secret text itself.
CREATE TABLE context_quarantine (
    item_id    TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    kind       TEXT NOT NULL,
    source     TEXT NOT NULL,
    reason     TEXT NOT NULL,
    created_at TEXT NOT NULL
);
