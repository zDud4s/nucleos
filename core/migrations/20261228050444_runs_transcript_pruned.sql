-- Retention marks the runs whose transcript it has already emptied, so a pass with nothing to do
-- reads an empty index range instead of rescanning history. NULL means "not yet pruned".
ALTER TABLE runs ADD COLUMN transcript_pruned_at TEXT;

-- Holds only the runs still to prune.
CREATE INDEX runs_transcript_unpruned ON runs (completed_at, created_at)
WHERE transcript_pruned_at IS NULL;

-- A marked run that gains transcript again goes back to the queue.
CREATE TRIGGER runs_unprune_on_event AFTER INSERT ON run_events
BEGIN
    UPDATE runs SET transcript_pruned_at = NULL
     WHERE id = NEW.run_id AND transcript_pruned_at IS NOT NULL;
END;

CREATE TRIGGER runs_unprune_on_transcript
AFTER UPDATE OF stdout, stderr, stdout_ref, stderr_ref, gate_output ON runs
WHEN NEW.transcript_pruned_at IS NOT NULL
     AND (NEW.stdout IS NOT NULL OR NEW.stderr IS NOT NULL OR NEW.stdout_ref IS NOT NULL
          OR NEW.stderr_ref IS NOT NULL OR NEW.gate_output IS NOT NULL)
BEGIN
    UPDATE runs SET transcript_pruned_at = NULL WHERE id = NEW.id;
END;
