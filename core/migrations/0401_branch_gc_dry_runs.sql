-- The one-off dry-run marker of `task_claims::branch_gc`: a row means the project already had its
-- first, never-deleting pass, so later passes delete for real. It replaces the `LIKE 'dry-run%'`
-- scan of `feed`. A project that only had the old feed line repeats the dry-run once, which deletes
-- nothing. DDL only: no backfill.
CREATE TABLE branch_gc_dry_runs (
    project_id TEXT PRIMARY KEY,
    done_at TEXT NOT NULL
);
