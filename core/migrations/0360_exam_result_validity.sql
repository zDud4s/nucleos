-- An exam result is evidence only while it is valid: not invalidated, and written by a protocol the
-- readers still trust. A row without a protocol version (written by a binary that predates this
-- column) is invalid by default. Nothing is ever deleted: invalid rows stay readable for audit.
ALTER TABLE area_exam_results ADD COLUMN protocol_version INTEGER;     -- NULL = unknown = invalid
ALTER TABLE area_exam_results ADD COLUMN invalidated_at TEXT;          -- RFC3339, NULL = not invalidated
ALTER TABLE area_exam_results ADD COLUMN invalidated_reason TEXT;

-- Every row that exists now was written before this protocol, and none of them measures what it
-- claims to. The reason says what is KNOWN about each one:
--   * principle_not_delivered: PROVEN. The row's (knowledge_id, round, task_id) pair has a result of
--     the other condition, and the two runs' prompts are byte-identical, so the principle never
--     reached the runner. Every partner of the row must agree (none with a missing run or a
--     different prompt).
--   * unaudited_legacy: nothing proves why. There is no audit, the run or the partner is missing,
--     or the prompts differ. The row is invalid all the same.
UPDATE area_exam_results
   SET invalidated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
       invalidated_reason = CASE WHEN
         EXISTS (SELECT 1 FROM area_exam_results p
                   JOIN runs rp ON rp.id = p.run_id
                   JOIN runs rr ON rr.id = area_exam_results.run_id
                  WHERE p.knowledge_id = area_exam_results.knowledge_id
                    AND p.round = area_exam_results.round
                    AND p.task_id = area_exam_results.task_id
                    AND p.condition <> area_exam_results.condition
                    AND rp.prompt = rr.prompt)
         AND NOT EXISTS (SELECT 1 FROM area_exam_results p
                   LEFT JOIN runs rp ON rp.id = p.run_id
                   LEFT JOIN runs rr ON rr.id = area_exam_results.run_id
                  WHERE p.knowledge_id = area_exam_results.knowledge_id
                    AND p.round = area_exam_results.round
                    AND p.task_id = area_exam_results.task_id
                    AND p.condition <> area_exam_results.condition
                    AND (rp.prompt IS NULL OR rr.prompt IS NULL OR rp.prompt <> rr.prompt))
         THEN 'principle_not_delivered' ELSE 'unaudited_legacy' END
 WHERE invalidated_at IS NULL;

-- Rounds restart logically: only valid rows count, so a knowledge row can start a new round 1 next
-- to its invalidated one. At most one valid result per (row, round, task, condition).
-- The WHERE is `valid_result_sql!()` verbatim (the literal 2 is EXAM_PROTOCOL_VERSION); a test reads
-- sqlite_master and keeps the two equal. A row from an old binary (no version, no audit) never
-- enters the index, so it can neither collide nor count.
CREATE UNIQUE INDEX idx_area_exam_results_valid
  ON area_exam_results (knowledge_id, round, task_id, condition)
  WHERE invalidated_at IS NULL AND protocol_version >= 2 AND subject_agent_id IS NOT NULL AND principle_knowledge_id IS NOT NULL AND runner IS NOT NULL AND model IS NOT NULL AND prompt_hash IS NOT NULL AND ((condition = 'with' AND principle_hash IS NOT NULL) OR (condition = 'without' AND principle_hash IS NULL));

-- A v2 result is a verifiable contract: a row that would count as valid must carry its launch audit
-- (effort alone is optional). There is no transition window. Invalidating a row stays possible
-- because the guard only looks at rows that are not invalidated. A row without a protocol version
-- (an old binary) is not guarded: it is simply never valid.
CREATE TRIGGER trg_area_exam_results_v2_insert
BEFORE INSERT ON area_exam_results
WHEN NEW.invalidated_at IS NULL AND NEW.protocol_version >= 2
     AND (NEW.invalidated_at IS NULL AND NEW.protocol_version >= 2 AND NEW.subject_agent_id IS NOT NULL AND NEW.principle_knowledge_id IS NOT NULL AND NEW.runner IS NOT NULL AND NEW.model IS NOT NULL AND NEW.prompt_hash IS NOT NULL AND ((NEW.condition = 'with' AND NEW.principle_hash IS NOT NULL) OR (NEW.condition = 'without' AND NEW.principle_hash IS NULL))) IS NOT 1
BEGIN
  SELECT RAISE(ABORT, 'exam result v2 requires the launch audit (subject, principle row, runner, model, prompt hash, principle hash exactly for the with condition)');
END;

CREATE TRIGGER trg_area_exam_results_v2_update
BEFORE UPDATE ON area_exam_results
WHEN NEW.invalidated_at IS NULL AND NEW.protocol_version >= 2
     AND (NEW.invalidated_at IS NULL AND NEW.protocol_version >= 2 AND NEW.subject_agent_id IS NOT NULL AND NEW.principle_knowledge_id IS NOT NULL AND NEW.runner IS NOT NULL AND NEW.model IS NOT NULL AND NEW.prompt_hash IS NOT NULL AND ((NEW.condition = 'with' AND NEW.principle_hash IS NOT NULL) OR (NEW.condition = 'without' AND NEW.principle_hash IS NULL))) IS NOT 1
BEGIN
  SELECT RAISE(ABORT, 'exam result v2 requires the launch audit (subject, principle row, runner, model, prompt hash, principle hash exactly for the with condition)');
END;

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

-- An invalidation always says why.
CREATE TRIGGER trg_area_exam_results_reason_insert
BEFORE INSERT ON area_exam_results
WHEN NEW.invalidated_at IS NOT NULL AND NEW.invalidated_reason IS NULL
BEGIN
  SELECT RAISE(ABORT, 'an invalidated exam result needs a reason');
END;

CREATE TRIGGER trg_area_exam_results_reason_update
BEFORE UPDATE ON area_exam_results
WHEN NEW.invalidated_at IS NOT NULL AND NEW.invalidated_reason IS NULL
BEGIN
  SELECT RAISE(ABORT, 'an invalidated exam result needs a reason');
END;
