-- The `running` rows of `verify_runs` (orphan reaper, stuck-unit sweep, queue depth, in-flight
-- twin lookup). `verify_runs_live` is partial on `status IN ('queued', 'running')`, and SQLite
-- cannot prove that `status = 'running'` implies that predicate, so those reads never used it and
-- scanned the whole history. This index has exactly the predicate they use.
CREATE INDEX verify_runs_running ON verify_runs (status) WHERE status = 'running';
