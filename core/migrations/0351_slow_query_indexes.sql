-- Indexes for the reads the daemon's slow-query log named, each found with EXPLAIN QUERY PLAN over
-- the schema after migration 0350. Every statement is IF NOT EXISTS, and there is no ANALYZE: the
-- live database is several GB and a full ANALYZE would hold the write lock for minutes.
--
--   verify queue read (verify/runs.rs `queued`)   SCAN verify_runs + USE TEMP B-TREE FOR ORDER BY
--   auto-resolve `answered_count` by node_id      SCAN decisions
--   `node_run_for_session` (devtime/store.rs)     SCAN work_node_runs, then one runs lookup per row
--   `cross_session_rows` (devtime/store/rules.rs) SEARCH by session, but every attempt row is read
--                                                 to test `lane` and to return its columns
--   `runs::api::search`                           scans every column from `runs`, where the columns
--                                                 after `prompt`/`stderr`/`stdout` sit behind
--                                                 their overflow pages
--   distill chat sweep (distill/chats.rs)         SEARCH runs by status, then a temp b-tree GROUP BY
--
-- The `verify_runs_origin` index already serves the `cancel_orphaned_queued` probe
-- (`status = 'queued' AND origin = ? AND origin_id IN (...)`), so it needs nothing new.

-- The queue in dispatch order. Partial, so it holds only the rows still waiting.
CREATE INDEX IF NOT EXISTS verify_runs_queued_order
    ON verify_runs (enqueued_ms, id) WHERE status = 'queued';

-- `answered_count` filters `origin IN (...)` and one of `node_id` / `tree_id`; `tree_id` already
-- has `decisions_tree`.
CREATE INDEX IF NOT EXISTS decisions_by_node_origin ON decisions (node_id, origin);

-- `node_run_for_session`: its only key into the join is `r.session_id`, and `work_node_runs` is keyed
-- `(node_id, run_id)`, so the join by `run_id` alone needs its own index.
CREATE INDEX IF NOT EXISTS runs_by_session ON runs (session_id) WHERE session_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS work_node_runs_by_run ON work_node_runs (run_id);

-- Covering for `cross_session_rows`: the lane and the window bound sit in the key, and every
-- column the read returns follows, so no attempt row is visited.
CREATE INDEX IF NOT EXISTS idx_devtime_attempts_lane_started ON devtime_attempts (
    session_id, lane, started_at, attempt_id, ended_at, tool_name, cmd_program, cmd_hash, outcome,
    error_class, reads
);

-- Covering for the run list's filter-and-order step: `search` picks the page of ids from this index
-- alone and fetches the wide columns only for those rows. Order first, then every column a filter
-- or the chat fold reads.
CREATE INDEX IF NOT EXISTS runs_search_cover
    ON runs (created_at, id, project_id, status, mode, chat_id, cost_usd);

-- The distill sweep's candidate set: completed assistant turns with output. The predicate repeats
-- the query's own terms so the planner can use the index; the key serves its GROUP BY chat_id and
-- both MAX() aggregates without visiting the table.
CREATE INDEX IF NOT EXISTS runs_chat_exchanges ON runs (chat_id, id, created_at)
    WHERE chat_id IS NOT NULL AND mode = 'assistant' AND status = 'completed'
      AND from_relay_id IS NULL AND stdout <> '';
