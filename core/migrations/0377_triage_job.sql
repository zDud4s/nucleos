-- Batched spec triage (D2): a question waits in the hidden `triage` status until the triage job has
-- read it against its spec. `triage_failures` counts failed attempts (three promote the row to
-- `open` with no proposal) and `triage_next_at` is the earliest time the next attempt may run.
ALTER TABLE spec_questions ADD COLUMN triage_failures INTEGER NOT NULL DEFAULT 0;
ALTER TABLE spec_questions ADD COLUMN triage_next_at TEXT;
