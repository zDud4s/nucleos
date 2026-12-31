-- A `POST /runs` order that cannot start now is held as a `runs` row in status `queued`: the reason it
-- waits, and the request it is started from. Both are NULL on a run that never waited; the reason is
-- cleared when the run starts.
ALTER TABLE runs ADD COLUMN queued_reason TEXT;
ALTER TABLE runs ADD COLUMN queued_request TEXT;

-- The starter loop asks for the queued rows every few seconds.
CREATE INDEX runs_queued ON runs (id) WHERE status = 'queued';
