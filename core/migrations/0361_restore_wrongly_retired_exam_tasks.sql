-- Puts back the tasks that were retired as non_discriminating on invalid results alone. Data only:
-- the same text is run by `restore_wrongly_retired_tasks`, so the migration and the function cannot
-- drift apart. A task is restored only when ALL hold:
--   * retired as 'non_discriminating' (a broken_key or hand-retired task stays retired);
--   * never restored before (one automatic restoration per task);
--   * no valid result at all, and every result has a readable timestamp;
--   * its results up to the retirement time, all invalid, are at least NON_DISCRIMINATING_MIN_RESULTS
--     (4) and share one non-zero score: they alone satisfy the retirement rule.
-- The valid-result predicate is `valid_result_sql!("r")` verbatim. The literals 4 and 2 are NON_DISCRIMINATING_MIN_RESULTS and EXAM_PROTOCOL_VERSION; a test keeps
-- them equal. The original retirement is recorded before it is cleared.
INSERT INTO area_exam_task_restorations
  (task_id, prior_retired_at, prior_retired_reason, basis, restored_at)
SELECT t.id, t.retired_at, t.retired_reason, 'retired_on_invalid_results_only',
       strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
FROM area_exam_tasks t
WHERE t.retired_at IS NOT NULL
  AND t.retired_reason = 'non_discriminating'
  AND julianday(t.retired_at) IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM area_exam_task_restorations p WHERE p.task_id = t.id)
  AND NOT EXISTS (SELECT 1 FROM area_exam_results r
                  WHERE r.task_id = t.id
                    AND r.invalidated_at IS NULL AND r.protocol_version >= 2 AND r.subject_agent_id IS NOT NULL AND r.principle_knowledge_id IS NOT NULL AND r.runner IS NOT NULL AND r.model IS NOT NULL AND r.prompt_hash IS NOT NULL AND ((r.condition = 'with' AND r.principle_hash IS NOT NULL) OR (r.condition = 'without' AND r.principle_hash IS NULL)))
  AND NOT EXISTS (SELECT 1 FROM area_exam_results r
                  WHERE r.task_id = t.id AND julianday(r.created_at) IS NULL)
  AND (SELECT COUNT(*) FROM area_exam_results r
       WHERE r.task_id = t.id AND julianday(r.created_at) <= julianday(t.retired_at)) >= 4
  AND (SELECT MIN(r.score) = MAX(r.score) AND MAX(r.score) <> 0 FROM area_exam_results r
       WHERE r.task_id = t.id AND julianday(r.created_at) <= julianday(t.retired_at)) = 1;

UPDATE area_exam_tasks
   SET retired_at = NULL, retired_reason = NULL
 WHERE retired_at IS NOT NULL
   AND id IN (SELECT p.task_id FROM area_exam_task_restorations p
              WHERE p.task_id = area_exam_tasks.id
                AND p.prior_retired_at = area_exam_tasks.retired_at
                AND p.prior_retired_reason = area_exam_tasks.retired_reason);
