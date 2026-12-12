-- Title fingerprint of a ticket: the hash of the sorted, de-duplicated, stop-word-free tokens of its
-- title (`task_claims::dedup::fingerprint`). An agent report or claim whose title fingerprints the
-- same as a live ticket's attaches to that ticket instead of opening a second one. NULL on rows
-- created before this column and on titles too short to fingerprint; readers compute it on demand.
-- Added column and index keep this migration DDL only.
ALTER TABLE task_claims ADD COLUMN title_fp TEXT;
CREATE INDEX task_claims_title_fp ON task_claims (project_id, title_fp) WHERE title_fp IS NOT NULL;
