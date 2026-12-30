-- The owner-approval request of a merge conflict in governed files (resolver/governance.rs):
-- which ticket carries it, for which paths, and whether the approval already released the row.
-- One row per queue request; `released_at` makes the release happen once per request.
CREATE TABLE vcs_governed_asks (
    request_id INTEGER PRIMARY KEY,
    ticket_id INTEGER NOT NULL,
    paths TEXT NOT NULL,
    created_at TEXT NOT NULL,
    released_at TEXT
);
