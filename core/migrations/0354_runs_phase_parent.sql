-- The phase a run plays (`plan`, `review`, ...) and the run that asked for it, set by `POST /runs`
-- with `phase` / `parent_run_id` (or the calling run named by the run-id header).
--
-- Labels written best effort after the INSERT, like `launched_by_chat_id`: the Fleet view parents a
-- phase run under its caller from `parent_run_id`, and nothing decides anything on either. TEXT and
-- INTEGER with no foreign key; NULL when the run was not asked for as a phase or had no caller.
ALTER TABLE runs ADD COLUMN phase TEXT;
ALTER TABLE runs ADD COLUMN parent_run_id INTEGER;
