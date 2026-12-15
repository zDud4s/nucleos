-- The resource manager's write-site ledger (F0): one row per persistent directory the daemon or a
-- tool writes to, with its owner, retention policy (JSON text) and last measured size. `held_reason`
-- records why a site is kept past its retention (`held_unmerged`, ...). `resource_actions` is the
-- audit trail of every reclaim decision, pruned after 365 days. Size samples live in the separate
-- `resources.db`, not here. No foreign keys, ids INTEGER, times as Unix seconds.
CREATE TABLE write_sites (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE,
    volume TEXT NOT NULL,
    project_id TEXT,
    owner_kind TEXT NOT NULL,
    owner_id TEXT,
    created_at INTEGER NOT NULL,
    created_by TEXT NOT NULL,
    state TEXT NOT NULL,
    last_used_at INTEGER,
    bytes_last INTEGER,
    bytes_peak INTEGER,
    sized_at INTEGER,
    cap_bytes INTEGER,
    retention TEXT NOT NULL,
    reclaim_at INTEGER,
    pinned INTEGER NOT NULL DEFAULT 0,
    held_reason TEXT
);

CREATE INDEX write_sites_kind ON write_sites (kind);
CREATE INDEX write_sites_project ON write_sites (project_id);
CREATE INDEX write_sites_state ON write_sites (state);

CREATE TABLE resource_actions (
    id INTEGER PRIMARY KEY,
    at INTEGER,
    resource TEXT,
    rung INTEGER,
    action TEXT,
    target TEXT,
    project_id TEXT,
    permission TEXT,
    outcome TEXT,
    reason TEXT,
    before_json TEXT,
    after_json TEXT,
    decision_id TEXT
);

CREATE INDEX resource_actions_at ON resource_actions (at);
