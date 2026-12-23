-- The run a delivered verify wake started, so the pre-tool hook can tell a verdict continuation
-- (nobody watches it, and it cannot wait for an approval) from any other run of the same lineage.
-- NULL for a wake delivered as a mid-run turn, which starts no run, and for a refused or pending
-- one. No foreign key, as in 0246.
ALTER TABLE verify_wakes ADD COLUMN child_run_id INTEGER;

CREATE INDEX verify_wakes_child ON verify_wakes (child_run_id);
