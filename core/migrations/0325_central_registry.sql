-- Central and nodes, phase 1: the project registry.
--
-- The central names a project by a uid it mints, so two machines holding the same repository
-- (same slug, same normalized git remote) are one project. A project with no remote is keyed
-- `(slug, NULL)` per machine and never merges: it runs only on its own node. SQLite treats NULLs
-- as distinct in a UNIQUE index, so that rule lives in `central::registry::assign`.
CREATE TABLE central_projects (
    project_uid TEXT PRIMARY KEY,
    slug        TEXT NOT NULL,
    remote      TEXT,
    created_at  TEXT NOT NULL,
    UNIQUE (slug, remote)
);

CREATE TABLE central_project_nodes (
    project_uid TEXT NOT NULL,
    machine_id  TEXT NOT NULL,
    last_seen   TEXT NOT NULL,
    PRIMARY KEY (project_uid, machine_id)
);

-- A node's copy of the registry it last read from its central. `machines` is a JSON array of
-- `{machine_id, name}`. The time of the last sync is `schema_meta['central.synced_at']`.
CREATE TABLE registry_copy (
    project_uid TEXT PRIMARY KEY,
    slug        TEXT NOT NULL,
    remote      TEXT,
    machines    TEXT NOT NULL
);

-- What this node last told the central about each of its projects: a slug and a remote, never a
-- path. `hash` changes exactly when the descriptor does, which is what bumps the outbox row.
CREATE TABLE project_descriptors (
    project_id TEXT PRIMARY KEY,
    slug       TEXT NOT NULL,
    remote     TEXT,
    hash       TEXT NOT NULL
);
