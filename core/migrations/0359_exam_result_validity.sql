-- An exam result is evidence only while it is valid: not invalidated, and written by a protocol the
-- readers still trust. A row without a protocol version (written by a binary that predates this
-- column) is invalid by default. Nothing is ever deleted: invalid rows stay readable for audit.
ALTER TABLE area_exam_results ADD COLUMN protocol_version INTEGER;     -- NULL = unknown = invalid
ALTER TABLE area_exam_results ADD COLUMN invalidated_at TEXT;          -- RFC3339, NULL = not invalidated
ALTER TABLE area_exam_results ADD COLUMN invalidated_reason TEXT;

-- Every row that exists now was produced while the principle never reached the exam runner, so none
-- of them measures what it claims to.
UPDATE area_exam_results
   SET invalidated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
       invalidated_reason = 'principle_not_delivered'
 WHERE invalidated_at IS NULL;

-- Rounds restart logically: only valid rows count, so a knowledge row can start a new round 1 next
-- to its invalidated one. At most one valid result per (row, round, task, condition).
-- The literal 2 is EXAM_PROTOCOL_VERSION; a test keeps the two equal.
CREATE UNIQUE INDEX idx_area_exam_results_valid
  ON area_exam_results (knowledge_id, round, task_id, condition)
  WHERE invalidated_at IS NULL AND protocol_version >= 2;

-- Append-only record of tasks put back in the bank after a wrong retirement. A table rather than
-- prior_* columns on the task: a task can be retired, restored and retired again, and columns would
-- keep only the last retirement.
CREATE TABLE area_exam_task_restorations (
  id                   INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id              INTEGER NOT NULL,
  prior_retired_at     TEXT NOT NULL,
  prior_retired_reason TEXT NOT NULL,
  basis                TEXT NOT NULL,
  restored_at          TEXT NOT NULL
);
CREATE INDEX idx_area_exam_task_restorations_task ON area_exam_task_restorations (task_id);
