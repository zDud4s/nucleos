-- `jobs.scope_gate`: the scope verification ticket a job's item gate is waiting on, as JSON
-- `{"ordinal":N,"pending":{ticket,tree,trusted,started_ms}}`. The gate submits once and polls this
-- ticket on later ticks (a daemon restart keeps it), so time queued behind other work never ends the
-- job. Cleared when the gate reaches a verdict.
ALTER TABLE jobs ADD COLUMN scope_gate TEXT;
