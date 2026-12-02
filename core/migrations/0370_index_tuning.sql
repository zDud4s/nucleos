-- Index tuning (db-scale G12). DDL only; no data is rewritten.
--
-- (a) `devtime_spans` read by window in `ORDER BY started_at, id` (`time_report` in
-- analytics/devtime/metrics.rs). The existing keys lead with `session_id` (0164) or with an
-- expression and a partial predicate (0211), so this order needed a sort of the whole window.
CREATE INDEX IF NOT EXISTS idx_devtime_spans_started ON devtime_spans (started_at, id);

-- (c) Indexes that are a strict prefix of another index on `runs` (same order, both non-partial)
-- serve nothing the longer one does not, and cost a write per run insert/update:
--   runs_by_created (created_at, id)  is a prefix of runs_search_cover (created_at, id, ...)  [0351]
--   runs_by_completed (completed_at)  is a prefix of runs_spend_cover (completed_at, ...)     [0320]
-- No `INDEXED BY` in core/src names either. (b) `run_events(created_at)` is not added: the
-- transcript prune filters on `runs` and joins `run_events` by `run_id`, which `(run_id, seq)` serves.
-- (d) `runs_spend_cover` / `runs_search_cover` stay as they are: each is read by name or as the
-- cover of a live query, and narrowing them would turn those reads back into table visits.
DROP INDEX IF EXISTS runs_by_created;
DROP INDEX IF EXISTS runs_by_completed;
