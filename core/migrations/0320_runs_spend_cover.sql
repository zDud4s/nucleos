-- A covering index for the budget's autonomous-spend read (`budget::autonomous_rows`). The cost
-- columns were added to `runs` by ALTER TABLE, so they sit after `stdout` in each row, and reading
-- them from the table walks every run's transcript overflow pages. With every column the query
-- names in the index, SQLite answers it from the index alone. Keyed on `completed_at` first, since
-- the query is bounded by the window it prices.
CREATE INDEX runs_spend_cover ON runs (
    completed_at, mode, from_relay_id, created_at, session_id, cost_usd, input_tokens,
    output_tokens, cache_read_tokens, num_turns, model_watch, model_requested_at
);
