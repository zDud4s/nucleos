-- Revalidation marker on knowledge rows. NULL = nothing pending.
-- 'pending_exam_revalidation' = the row was promoted out of trial by an area-exam verdict. Those
-- verdicts compared two byte-identical prompts (the principle never reached the agent), so they
-- measured noise and the promotion has to be earned again under a revised methodology.
-- Nothing is deleted and status/trial are left as they were: only the marker is added.
ALTER TABLE knowledge ADD COLUMN revalidation TEXT;

-- Backfill criterion: an active area row whose history holds the note the exam writes when it
-- confirms a trial (confirm_trial_noted from area::exam, note 'exam: gain ...'). An owner approval
-- writes a different note, so owner-confirmed and distilled rows are not marked.
UPDATE knowledge SET revalidation = 'pending_exam_revalidation'
 WHERE scope_kind = 'area' AND status = 'active' AND trial = 0
   AND id IN (SELECT knowledge_id FROM knowledge_events WHERE note LIKE 'exam: gain %');
