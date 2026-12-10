-- The distill tree sweep ran on every worker tick as a scan of tree_jobs with, per candidate, a scan
-- of distill_queue (its unique index leads with `cause` and reaches `tree_id` only through IFNULL,
-- so it cannot answer `tree_id = ?`). Under load the scan held a read snapshot for seconds and
-- starved the writers behind it.
CREATE INDEX IF NOT EXISTS distill_queue_by_tree ON distill_queue (tree_id, cause) WHERE tree_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS tree_jobs_by_state_updated ON tree_jobs (state, updated_at);
