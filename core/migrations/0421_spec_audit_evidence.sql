-- Evidence-based audit. How many times a criterion went back to the tree for missing evidence lives on
-- the criterion itself, so a re-extraction (which replaces the rows) starts it at 0 again.
ALTER TABLE spec_criteria ADD COLUMN evidence_rounds INTEGER NOT NULL DEFAULT 0;

-- The last audit of each spec: the pair it judged (spec content_sha, branch sha) and what rebuilds its
-- report, so the same pair is never audited twice, across daemon restarts too.
CREATE TABLE spec_audit_records (
    spec_id         TEXT PRIMARY KEY,
    content_sha     TEXT NOT NULL,
    branch_sha      TEXT NOT NULL,
    reviewer_run_id TEXT NOT NULL,
    verify          TEXT NOT NULL,
    verdict         TEXT NOT NULL,
    status          TEXT NOT NULL,
    recorded_at     TEXT NOT NULL
);
