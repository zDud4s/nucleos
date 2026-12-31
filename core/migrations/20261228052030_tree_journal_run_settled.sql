-- `sync_closed_runs` read every `run_opened` row ever written, with an unindexed look-up of its
-- `run_closed` fact, on every pass. `run_settled` is bookkeeping on a `run_opened` row, not part of
-- the fact: NULL while the run may still need its `run_closed`, 1 once the daemon has nothing left
-- to do for it. Rows written before this migration start NULL and the sync itself settles them.
ALTER TABLE tree_journal ADD COLUMN run_settled INTEGER;

-- The open runs only.
CREATE INDEX tree_journal_open_runs ON tree_journal (kind)
    WHERE kind = 'run_opened' AND run_settled IS NULL;

-- "Does this run have its `run_closed` already?"
CREATE INDEX tree_journal_closed_runs ON tree_journal (tree_job_id, json_extract(payload, '$.run_id'))
    WHERE kind = 'run_closed';
