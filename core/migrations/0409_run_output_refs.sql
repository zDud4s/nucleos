-- Blob references for the large text columns that G6 moves out of SQLite. When the text is at or
-- over the blob threshold the writer stores it as a file under the data directory's `blobs/`, sets
-- the column NULL and the ref column to the blob ref (`runs/<id>.stdout.raw`). NULL ref = the text
-- (if any) is in the column. Only `runs.stdout_ref` / `runs.stderr_ref` have a writer so far;
-- `run_events.payload_ref` and `shadow_decisions.outcome_ref` are added now so that a later writer
-- needs no schema change, and stay NULL until their readers go through one function.
-- Added columns only: this migration is DDL only.
ALTER TABLE runs ADD COLUMN stdout_ref TEXT;
ALTER TABLE runs ADD COLUMN stderr_ref TEXT;
ALTER TABLE run_events ADD COLUMN payload_ref TEXT;
ALTER TABLE shadow_decisions ADD COLUMN outcome_ref TEXT;
