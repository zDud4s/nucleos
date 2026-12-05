-- Covering index for the analytics reads of finished runs (`analytics::sessions::finished_runs`,
-- `analytics::accounts::run_totals`). Their columns sit after `stdout` in each `runs` row, so
-- reading them from the table walks the transcript overflow pages; with all of them in the index
-- SQLite never touches the table.
CREATE INDEX IF NOT EXISTS runs_analytics_cover ON runs (
    completed_at, imported_at, project_id, mode, session_id, created_at, cost_usd, input_tokens,
    cache_read_tokens, cache_creation_tokens, output_tokens, gate_status, model_watch,
    model_requested_at, account_id, machine_id
);

-- The replica half of `unified_runs`, bounded by the same window.
CREATE INDEX IF NOT EXISTS replica_rows_runs_completed ON replica_rows (completed_at)
    WHERE kind = 'runs';
