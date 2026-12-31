-- Indexes for the verify queue view (`verify::runs::queue`) and the ended-run probe
-- (`verify::ended_run`), so neither grows with the history of `verify_runs`.
--
-- The queued units in id order: `verify_runs_queued_order` is keyed by `enqueued_ms`, and SQLite
-- cannot use `verify_runs_live` for `status = 'queued'` alone (see 0402).
CREATE INDEX verify_runs_queued ON verify_runs (status) WHERE status = 'queued';

-- Finished units newest first (the rowid ends every key), one per filter the view accepts. Partial
-- on the finished rows, so no live read ever picks one of them.
CREATE INDEX verify_runs_done_project ON verify_runs (project_id)
    WHERE status NOT IN ('running', 'queued');
CREATE INDEX verify_runs_done_worktree ON verify_runs (worktree)
    WHERE status NOT IN ('running', 'queued');
CREATE INDEX verify_runs_done_status ON verify_runs (status)
    WHERE status NOT IN ('running', 'queued');
CREATE INDEX verify_runs_done_project_status ON verify_runs (project_id, status)
    WHERE status NOT IN ('running', 'queued');
CREATE INDEX verify_runs_done_worktree_status ON verify_runs (worktree, status)
    WHERE status NOT IN ('running', 'queued');
