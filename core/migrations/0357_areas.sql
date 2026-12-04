CREATE TABLE areas (
  slug             TEXT PRIMARY KEY,
  display_name     TEXT NOT NULL,
  last_study_at    TEXT,                       -- RFC3339, NULL = never studied
  study_in_flight  INTEGER NOT NULL DEFAULT 0, -- 0/1
  study_started_at TEXT,                       -- set with study_in_flight=1; stale-reset guard
  created_at       TEXT NOT NULL
);
ALTER TABLE agents ADD COLUMN area TEXT;       -- NULL = no area; references areas.slug (no FK: ALTER)
CREATE INDEX idx_agents_area ON agents (area);

-- seed + backfill (package agents by package_ref prefix; every installed version matches)
INSERT INTO areas (slug, display_name, created_at) VALUES
  ('coding','Coding',datetime('now')),('review','Review',datetime('now')),('research','Research',datetime('now'));
UPDATE agents SET area='coding'   WHERE source='package' AND package_ref LIKE 'coder@%';
UPDATE agents SET area='review'   WHERE source='package' AND package_ref LIKE 'reviewer@%';
UPDATE agents SET area='research' WHERE source='package' AND package_ref LIKE 'researcher@%';

CREATE TABLE area_study_queue (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  area        TEXT NOT NULL,
  reason      TEXT NOT NULL,                  -- 'new_area' | 'few_permanent' | 'stale'
  state       TEXT NOT NULL DEFAULT 'queued', -- 'queued' | 'running' | 'done' | 'failed'
  run_id      INTEGER,                        -- the researcher run, once launched
  error       TEXT,
  enqueued_at TEXT NOT NULL,
  started_at  TEXT,
  finished_at TEXT
);
CREATE UNIQUE INDEX idx_area_study_open ON area_study_queue (area) WHERE state IN ('queued','running');

CREATE TABLE area_exam_tasks (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  area           TEXT NOT NULL,
  kind           TEXT NOT NULL,               -- 'coding' | 'review' | 'research'
  prompt         TEXT NOT NULL,
  answer_key     TEXT NOT NULL,               -- JSON, shape per kind (4.5)
  source_ref     TEXT,
  created_at     TEXT NOT NULL,
  retired_at     TEXT,
  retired_reason TEXT                         -- 'non_discriminating' | 'broken_key' | other
);
CREATE INDEX idx_area_exam_tasks_area ON area_exam_tasks (area, retired_at);

CREATE TABLE area_exam_results (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  knowledge_id INTEGER NOT NULL,
  task_id      INTEGER NOT NULL,
  round        INTEGER NOT NULL,              -- 1-based
  condition    TEXT NOT NULL,                 -- 'with' | 'without'
  score        REAL NOT NULL,                 -- 0.0..1.0, mechanical
  run_id       INTEGER,
  created_at   TEXT NOT NULL
);
CREATE INDEX idx_area_exam_results_k ON area_exam_results (knowledge_id, round);

ALTER TABLE distill_queue ADD COLUMN team_run_id TEXT;   -- team_runs.id is TEXT
-- the unique key (0317) must cover team_run_id, or INSERT OR IGNORE drops a second team-run row of the same cause
DROP INDEX distill_queue_once;
CREATE UNIQUE INDEX distill_queue_once
  ON distill_queue (cause, IFNULL(job_id, -1), IFNULL(item_id, -1), IFNULL(run_id, -1),
                    IFNULL(tree_id, ''), IFNULL(node_id, ''), IFNULL(request_id, -1),
                    IFNULL(decision_id, ''), IFNULL(team_run_id, ''));
