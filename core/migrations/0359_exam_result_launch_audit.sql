-- What each exam answer was actually run with, so two conditions of one (round, task) pair can be
-- shown to differ only by the principle. All nullable: rows written before this migration, and
-- rows from a scripted runner, carry none of it.
ALTER TABLE area_exam_results ADD COLUMN subject_agent_id TEXT;
-- The principle's knowledge row and a sha256 of the line injected; NULL for the "without" condition.
ALTER TABLE area_exam_results ADD COLUMN principle_knowledge_id INTEGER;
ALTER TABLE area_exam_results ADD COLUMN principle_hash TEXT;
-- The engine the run used (read back from the run row after routing).
ALTER TABLE area_exam_results ADD COLUMN runner TEXT;
ALTER TABLE area_exam_results ADD COLUMN model TEXT;
ALTER TABLE area_exam_results ADD COLUMN effort TEXT;
-- sha256 of the full prompt delivered to the runner.
ALTER TABLE area_exam_results ADD COLUMN prompt_hash TEXT;
