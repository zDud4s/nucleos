-- runs_successor_index
-- Lineage walks ask "which run handed off to this one?" once per hop; without this it scans `runs`.
CREATE INDEX idx_runs_successor ON runs (successor_run_id) WHERE successor_run_id IS NOT NULL;
